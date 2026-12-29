//! The encoder's target rate from the viewers' link feedback: AIMD on the worst viewer, with a
//! memory of the link's capacity.
//!
//! One encoder feeds every viewer, so the most congested link sets the rate. Per viewer, each
//! sample (about one a second) gives the share of sent packets the browser asked for again
//! (NACK, each sequence number once per second), the RTT and the jitter of a new receiver
//! report, the report's loss, which only backs the NACK signal up because retransmissions and
//! reordering distort the receiver's count, and the packets that got through between the
//! reports (the highest sequence number's advance less the losses). The RTT is the main delay
//! signal: 100 ms in every clean netem run of 2026-12-15, ~505 ms in A and E2 when they
//! collapsed. A viewer is:
//! - congested: NACKs ask for 5% or more of the packets (over 2 s), corroborated (below); or a
//!   new report's RTT is 100 ms over its baseline, or 80 ms over the report before; or the
//!   jitter is 4 times its baseline and 15 ms over it *and* the RTT is 50 ms over its baseline
//!   or NACKs ask for 2% or more, for 2 new reports in a row; or the report loses 10% while
//!   NACKs ask for 2% or more;
//!   or nothing (no report, no NACK) has come for 5 s (once per silence: see below);
//! - uncertain: nothing has come for 3 s; the rate cannot climb;
//! - unmeasured: no report with an RTT yet; the rate cannot climb (E2, 2026-12-15, climbed at
//!   1.8 s with none, and its first RTT came at 346 ms);
//! - clean: NACKs under 2% and the latest RTT under baseline + 30 ms, or over 3 s old;
//! - otherwise neither, and the rate holds.
//!
//! An RTT 30 ms or more over its baseline stops the climb until a report brings a lower one, for 3
//! s from when it came at most: a report without an RTT (about one in eight: it echoes the same
//! sender report as the one before) says nothing, and does not make the link clean. Until
//! 2026-12-17 the climb stopped only at 50 ms over (100 within 3 s of a keyframe): in the rate
//! simulator E2 seed 1 climbed at 47 ms over, and again at the next tick, with the link's buffer
//! full. The cost is I1's climb, whose jitter alone passes 30 ms (the ceiling at 13.0 -> 15.5 s at
//! the 90th percentile of 200 seeds).
//!
//! A sample takes what every report of its interval says ([`Sample::with_reports`]). The browser
//! reports every 0.5-1.5 s and the controller ticks every second, so one sample in seven has two
//! reports or more; until 2026-12-17 only the last one counted, and when that one echoed the
//! sender report of the one before, the RTT was lost: about 4% of them in the rate simulator (9%
//! more give way to a newer one of the same interval, then and now), and the longest time without
//! one was 8 s at the ticks, 3 s in the reports. E2 seed 10 climbed into
//! a full buffer with reports at 164 and 336 ms that no tick saw, and seed 63 with 293, 512 and 506
//! (2a9a4f7's message says that no report brought seed 10 an RTT: wrong). 200 seeds, before and
//! after: the drop on E2 0.43 -> 0.28%, on A 0.47 -> 0.36%, on H 0.87 -> 0.83% in the mean; the
//! worst stall 7.0 -> 5.0, 5.5 and 6.0 s.
//!
//! One report, one decrease: once a report's delay has lowered the target it counts no more
//! (the same report seen at the next tick, or a report echoing the same sender report, whose
//! RTT is the same measure again: `feedback` gives it none). An IDR's burst at the pacer's
//! boost through a tight link raises the RTT of one report (64-81 ms at 6 Mbit/s, ~130 ms at
//! 2.5 in the rate simulator): within 3 s of a keyframe the RTT signal needs 2 reports in a
//! row, and a rise under the congested one leaves the RTT clean, unless the stream without its
//! keyframes sends 5% over what got through (the queue then grows on its own).
//!
//! The jitter alone never lowers the rate and never stops it climbing: our own pacer's queue
//! raises it (C-heavy, 2026-12-15: 7.8 ms at the start, then 83-172 ms with the RTT at its
//! baseline), and so does an IDR's burst; it needs 2 reports in a row.
//!
//! A viewer that went silent cannot be trusted: its link may be the one that broke, or its
//! browser may have stopped (a hung tab, its ICE still answering, so its session stays open).
//! 3 s without a report or a NACK: no climbing; 5 s: one decrease (anchored as any other), and
//! no more for that silence; 10 s: it leaves the calculation ([`SilenceEvent::Ignored`]) until
//! a report or a NACK comes again ([`SilenceEvent::Back`]). One stopped tab can cost the others
//! one step, never the floor.
//!
//! Random loss of about 1% (Wi-Fi, a noisy path) shows as NACKs for about 1% of the packets,
//! with no delay: clean, so it never lowers the rate. The RTT baseline is the lowest RTT of the
//! reports over the last 30 s (reports without one say nothing): a congested first report
//! (E2's 346 ms) gives way to the first lower one at once. A path that really changed keeps
//! its higher RTT: once the last low report is 30 s old, that is the baseline. The jitter
//! baseline is the median over the last 30 s of the jitters of clean reports (RTT clean, NACKs
//! under 2%) from 10 s after the viewer joined: a minimum would keep the start's near-idle
//! value.
//!
//! NACKs need corroboration (item 45): a packet that a later one overtakes is asked for at once
//! and then arrives (I1, netem `delay 50ms 20ms`: 74.6% of the packets NACKed in the netem run
//! of 2026-12-17, nothing lost; ~39% in the rate simulator's model of item 43, and both
//! controllers sat at the floor). NACKs
//! count in full only with the browser losing 2% or more by its own cumulative count (the
//! highest sequence number's advance less the packets received) over each of its last two
//! report intervals, or the RTT over its baseline by more than 50 ms; otherwise they count
//! only as much as the browser lost. Two intervals because a packet still late at one report
//! counts lost in it and found in the next; not the reports' loss fraction, which a late
//! packet raises (~2.5% at 4 Mbit/s on I1); not the RTT 30 ms over its baseline, which I1's
//! jitter alone reaches (39 ms of spread). In the rate simulator (10 seeds) I1 then holds the
//! ceiling with no decrease (goodput from 20 s 2.0 -> 4.2 Mbit/s) and J no longer leaves it;
//! the cost is the NACKs of an early overflow without a queue yet seen (A seed 3: the first
//! decrease 0.5 s later, drops 0.33 -> 0.83%; H 1.09 -> 1.25%).
//!
//! Congested: the target drops to 0.85 of the lower of itself and the peak rate actually sent
//! (1 s windows over the last 5 s), so a target far above what the screen needs comes down to
//! where the stream is in one step; then nothing changes for 2 s (the feedback lags by an RTT
//! and a report interval). Clean: it climbs by 5% of the ceiling per second (6% before the
//! first congestion), but never above 1.5 times the peak sent over the last 10 s (or 1 Mbit/s
//! if that is higher): a still screen sends little, and a target far above it would only be
//! found to be too high once the screen moves. It starts at the floor (nothing is known about
//! the link before the first report) and stays between the floor and the ceiling (the
//! `--bitrate`). The cost on the ramp: the first RTT comes 1-2 s after the stream starts, then
//! 1.5 to 4 Mbit/s at 6% takes ~10.4 s; in the rate simulator the ceiling comes at 12-13 s,
//! against 11-12 s from the old 2 Mbit/s start with no wait (at 5% it would be 14-15 s).
//!
//! The first climb is faster ([`Tuning::fast_start`]; the default `--bitrate` is 6M since
//! 2026-12-29, and 6% of it a second took ~13 s from the floor): each clean second with a new RTT of
//! every viewer multiplies the target by 1.25, up to 75% of the ceiling, for 15 s at most. It is over
//! for good at the first viewer that is not clean (congested, or the RTT or the NACKs merely up);
//! from there on, or from 75% on, everything is as described here. The climb cap holds it as any
//! other climb. The example `fast-start` (`--sweep --fill 0.9`: links of 2 to 6 Mbit/s 0.25 apart,
//! 150 seeds, P frames of 0.9 of the target as in the phone's sessions of that day), the first 20 s:
//! - 4.5 Mbit/s at 7.7 s, not 10.9, on a link with room;
//! - the price, on links of 2-3 Mbit/s: 2.4 -> 4.0% dropped and 0.4 s more of stalls; of 3-4.5:
//!   1.2 -> 1.5% and 0.2 s; of 4.5-6: none. The reports show a queue 1-2 s late, and the target went
//!   up 25% or 56% meanwhile;
//! - by 1.2: 8.6 s, and 3.0% on 2-3 Mbit/s; by 1.35: 6.5 s and 5.7%. More than 1.35 brings nothing:
//!   the climb cap is 1.5 times what is sent;
//! - by 1.25 up to the ceiling itself: 0.2 -> 0.8% dropped on 4.5-6 Mbit/s;
//! - starting higher instead (nothing measured yet): from 2.5 Mbit/s 8.6% dropped on 2-3 Mbit/s,
//!   from 4 Mbit/s 26%.
//!
//! The ceiling itself costs a weak link more than that: on E2 (2.5 Mbit/s, 60 s, 300 seeds, the
//! simulator's moving page) 0.30% dropped at a 4 Mbit/s ceiling with the 6%, 0.71 at 6 Mbit/s with
//! it (6% of more), 0.94 with the fast start.
//!
//! It belongs to the stream, not to each viewer: one who joins later finds the rate where it is, and
//! so does one who comes back to an empty room within 30 s. After 30 s in a row with nobody the
//! caller starts over with a new controller ([`EmptyRoom`]): on a link of 2.5 Mbit/s, coming back
//! at 6 Mbit/s dropped 38% of the first 20 s in the rate simulator, starting over 5%.
//!
//! Capacity memory (the netem runs of 2026-12-15 sawed between ~1.6 and ~2.7 Mbit/s, a
//! decrease every ~10-15 s): a decrease for congestion with a queue behind it (the RTT over
//! its baseline by more than 50 ms, or by more than 30 ms with the reports losing 2% or more)
//! measures what the viewer got, the packets that got through between its latest two reports
//! at the window's mean packet size (the reports see the link's own pace: a queue that grows
//! without loss still delivers only what the link carries) or, before two reports, the rate
//! sent less the share lost. The target then goes no higher than what sends 0.9 of it through
//! the pacer (which sends up to `sending_factor`, 1.3, times the target): at once, as the
//! decrease, and as the climb's cap, the climb slowing to 1% of the ceiling per second from 85%
//! of it. Loss with the RTT at its baseline (J: bursts on a link with room) lowers the target
//! all the same but records nothing, and the climb recovers (item 44; item 40 recorded every
//! decrease, and J then stayed under a burst's rate for 60 s, one seed at the floor). A later
//! decrease of the same congestion (within 5 s) replaces the measure only if it lost packets
//! (the link still overflowed); without loss it measures a stream already slowed down. Within
//! the 2 s wait, a report after the decrease that lost packets over its own interval, with a
//! queue, corrects the target down to its measure at once (H, a link down from 6 to 2.5 Mbit/s:
//! the first measure straddles the drop).
//!
//! One RTT alone (Wi-Fi, a phone on 2.4 GHz, 2026-12-23: one RTT in four is 50 ms or more over the
//! baseline with nothing queued): the decrease applies at once, as for any other, but it is undone,
//! target and capacity as they were, if the RTT before it was within 50 ms of the baseline and the
//! next one, 3 s later at most, is too, with nothing lost ([`Action::Undone`]). Waiting for the
//! second RTT before the decrease doubled E2's drops in the rate simulator. A decrease can relieve
//! a real queue and look the same, so at most one is undone in 30 s: the next one stays. An RTT over
//! 3 s old is no evidence of a queue (that session's first two capacities came with RTTs 5 and 8 s
//! old).
//!
//! A capacity is provisional: if the next RTT of the viewer behind it, 3 s later at most, is within
//! 50 ms of the baseline, no queue was there, and the capacity is discarded; the decrease stays
//! ([`Tuning::capacity_provisional`]). A real queue usually takes longer to drain: that RTT still
//! shows it (E2, H and A, 400 ms of buffer, keep theirs in the rate simulator). One of 60 or 100 ms
//! may be gone by then, and its link fills again within seconds: so at most one capacity is discarded
//! in 30 s, the next one stays ([`Tuning::discard_apart`]). In the second Wi-Fi session (2026-12-24) the RTT
//! was 50 ms over for seconds in a row, bursts of loss met it by chance, and caps with nothing behind
//! them held the target for 98 s. Asking for two or three high RTTs *before* recording costs E2 and H
//! up to twice the drop: the capacity also makes the first decrease deep enough. And nothing is
//! recorded while the stream sends under half the target: that session's 1.2 Mbit/s of content
//! became a cap of 1.5 ([`Tuning::capacity_needs_filling`]).
//!
//! The cap holds until a probe moves it (item 44; item 40's aged out after 60 s, and H then
//! stayed at 1.6 Mbit/s for the 30 s after its link came back to 6). After 10 s quiet at the
//! cap (every viewer's RTT within 30 ms of its baseline, NACKs under 2%), a probe: the target
//! 25% higher, keyframes at the pacer's sustained rate. Two reports quiet since (at least 2 s
//! after it started): the link has room, the cap is gone and the target climbs as on any clean
//! link (a cap moved up 25% per probe, a probe every ~13 s, brought H back to 3.5 Mbit/s only
//! after up to 70 s in the rate simulator). A report with the RTT over 50 ms: back to the
//! target before the probe at once (not 0.85 of it), what got through recorded as the
//! capacity, and the next probe after twice the quiet time (10, 20, 40 s at most; a probe that
//! passed sets it back to 10). Between 30 and 50 ms, or no verdict in 5 s, the probe cannot
//! pass: it ends the same way, with nothing recorded. On that Wi-Fi link half the RTTs are 30 ms
//! over, and 10 s without one hardly ever come: after 30 s at the cap without a decrease or a probe,
//! a lenient one, that single RTT peaks neither put off nor fail
//! ([`Tuning::lenient_probe_after`]). In the rate simulator (10 seeds) a probe
//! that waited for the RTT over 50 ms filled E2's queue for up to 4 s: the RTT of a report
//! echoes a sender report up to a second old, and the probe sends 1.125 times the link.
//!
//! Keyframes pass at the pacer's boost (3 x the target) only while every viewer's RTT is clean
//! and no probe is under way ([`RateController::keyframe_boost`]): an IDR at the boost into a
//! queue that grows loses its tail and needs another PLI (A, 2026-12-15: the stall from 5.7 to
//! 12.7 s). In the rate simulator, 10 seeds, 7490a6f's controller lost packets of 38% of its
//! IDRs in A and 54% in E2, and with this rule alone 13% and 33% (PLIs 49 to 26, 85 to 51);
//! with the rest of item 40 the queue hardly ever fills, and the rule changes little (0-2%
//! against 2-5%).
//!
//! Application-limited: when the stream sends under half the target (1 s peaks) for 3 s in a
//! row with no viewer congested (a still screen), the target and the climb cap are frozen:
//! nothing climbs, nothing decays, so movement gets the rate it had before. Movement (a second
//! at half the target or more) ends it, and for the next 10 s the cap is at least the frozen
//! one. Congestion ends it too (the decrease applies). A second with an IDR (periodic, PLI or
//! a viewer joining) is left out of the test either way, and out of the climb cap's peak: an
//! IDR alone is not movement, nor what the screen needs. The time application-limited adds up
//! across short exits (under 2 s), and once it reaches 60 s the freeze expires and the target
//! goes to min(target, [`FREEZE_EXPIRY_BPS`]): the link may have changed since. 2 s or more of
//! movement or congestion starts the count again. A decrease anchors to the peak sent only when
//! that peak is at least half the target; below, it is 0.85 x target (a still screen's low rate
//! says nothing about the link).
//!
//! Pure: time is a `Duration` on the caller's clock; nothing here reads a clock or does I/O.

use std::{collections::HashMap, collections::VecDeque, time::Duration};

/// Lowest target, for the screen at 1080p and 30 fps: a still 1080p screen already costs about
/// 1.3 Mbit/s at 30 fps (KWin delivers identical frames, each P-frame ~5.4 KB whatever the QP,
/// and Mesa forces skip_frame off), so the encoder cannot honour a lower target and the
/// congestion would stay. Going lower needs fewer frames (dedupe, a lower fps) or a smaller
/// picture (a resolution ladder), not a lower number here.
pub const FLOOR_1080P30_BPS: u32 = 1_500_000;
/// Where an application-limited freeze that expired puts the target, at most (the link may
/// have changed since; see the module documentation).
pub const FREEZE_EXPIRY_BPS: u32 = 2_000_000;
/// The climb cap (1.5 times the peak sent) is never lower than this (nor than the floor).
pub const MIN_INCREASE_CAP_BPS: u32 = 1_000_000;

/// An RTT says something about the link for this long after its report came, unless a newer one
/// comes: for the controller ([`Tuning::rtt_unclean_for`]) and for the NACK responder
/// ([`resend_interval`](crate::resend_rules::resend_interval)).
pub const RTT_VALID_FOR: Duration = Duration::from_secs(3);

/// How long the room has been empty: after [`Self::STARTS_OVER`] in a row with no viewer the rate
/// starts over, with a new controller. What it knew was about links that are gone.
#[derive(Debug, Clone, Copy, Default)]
pub struct EmptyRoom {
    /// Someone was here since the last start
    used: bool,
    since: Option<Duration>,
}

impl EmptyRoom {
    pub const STARTS_OVER: Duration = Duration::from_secs(30);

    /// Whether anyone is here at `now`; true if it is time to start over (once).
    pub fn update(&mut self, occupied: bool, now: Duration) -> bool {
        if occupied {
            *self = Self {
                used: true,
                since: None,
            };
            return false;
        }
        if !self.used {
            return false;
        }
        let since = *self.since.get_or_insert(now);
        let over = now.saturating_sub(since) >= Self::STARTS_OVER;
        if over {
            *self = Self::default();
        }
        over
    }
}

/// The first climb, faster than the ones after it ([`Tuning::fast_start`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FastStart {
    /// The target is multiplied by this per second, after each second that a new RTT of every
    /// viewer showed clean (never less than the climb of [`Tuning::first_increase_per_second`])
    pub factor: f64,
    /// It is over once the target got to this share of the ceiling: its steps are the largest
    /// there, and the reports show a queue 1-2 s late
    pub up_to: f64,
    /// It is over this long after the first of those seconds, whatever the target got to
    pub lasts: Duration,
}

/// What the controller reacts to, and how much.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    pub decrease_factor: f64,
    /// No change after a decrease for this long
    pub hold_after_decrease: Duration,
    /// Climb per second on a clean network, as a share of the ceiling...
    pub increase_per_second: f64,
    /// ...and before the first congestion (nothing measured yet: the start is the floor)
    pub first_increase_per_second: f64,
    /// The first climb multiplies the target instead, up to the first sign of congestion (None:
    /// `first_increase_per_second` only)
    pub fast_start: Option<FastStart>,
    /// NACKed share of sent packets: at or over `nack_congested` congested, under `nack_clean`
    /// clean
    pub nack_congested: f64,
    pub nack_clean: f64,
    /// Window the NACK share is taken over
    pub nack_window: Duration,
    /// One report this far over the RTT baseline is congestion...
    pub rtt_rise_congested: Duration,
    /// ...and so is a rise this large from the previous report's RTT
    pub rtt_step_congested: Duration,
    /// Under this far over the baseline the RTT is clean (the keyframes' boost, the NACKs'
    /// corroboration, a probe's failure; the climb too without `rtt_unclean_for`)
    pub rtt_rise_clean: Duration,
    /// An RTT over its baseline by `rtt_quiet` or more holds the climb this long, or until a report
    /// brings another RTT (None: only by `rtt_rise_clean`, until another RTT, and not after a
    /// keyframe's burst; as at item 52)
    pub rtt_unclean_for: Option<Duration>,
    /// The baseline is the lowest RTT of the reports over this window
    pub rtt_baseline_window: Duration,
    /// Jitter congested at `jitter_factor` times the baseline and `jitter_rise` over it
    pub jitter_factor: f64,
    pub jitter_rise: Duration,
    pub jitter_baseline_window: Duration,
    /// Jitter samples enter the baseline only from this long after the viewer joined
    pub jitter_baseline_after: Duration,
    /// Receiver report loss that counts (with NACKs at `nack_clean` or more)
    pub report_loss_congested: f64,
    /// New reports in a row the RTT signal must show before it counts...
    pub rtt_persistence: u32,
    /// ...or this many with a keyframe sent within `keyframe_rtt_window`: our own IDR's burst
    /// through a tight link raises the RTT of one report (the sender report behind it, echoed
    /// by a receiver report up to 1.5 s later), and that is not congestion
    pub rtt_persistence_after_keyframe: u32,
    pub keyframe_rtt_window: Duration,
    /// ...and the jitter signal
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
    /// min(target, FREEZE_EXPIRY_BPS))...
    pub app_limited_expiry: Duration,
    /// ...a count that only starts again after this long not application-limited
    pub app_limited_reset_after: Duration,
    /// The pacer sends up to this many times the target (`send_pacer`, `--pacer-factor`): what
    /// a capacity estimate allows as a target
    pub sending_factor: f64,
    /// Capacity memory (false: none, as before item 40 a)...
    pub capacity_memory: bool,
    /// ...after a decrease for congestion the climb stops where the target would send this
    /// share of the rate delivered...
    pub capacity_share: f64,
    /// ...for this long (then it may climb past it, slowly), when `probe` is off
    pub capacity_max_age: Duration,
    /// From this share of that cap on (and past it, once it aged), the climb is this share of
    /// the ceiling per second
    pub capacity_near: f64,
    pub slow_increase_per_second: f64,
    /// Decreases this close together are one congestion: the estimate keeps its highest
    pub capacity_episode: Duration,
    /// Keyframes pass at the pacer's boost only while every viewer's RTT is clean (a queue that
    /// does not grow)
    pub boost_needs_clean_rtt: bool,
    /// Within this of its baseline the RTT shows no queue at all (the wait before a probe, a
    /// probe's pass); over it, with the report losing `nack_clean`, a queue that overflowed
    pub rtt_quiet: Duration,
    /// Item 44: a decrease records the capacity only with a queue behind it: the RTT over its
    /// baseline by more than `rtt_rise_clean`, or by more than `rtt_quiet` with the reports of
    /// the NACK window losing `nack_clean` or more (false: every decrease for congestion, item
    /// 40 a)
    pub capacity_needs_queue: bool,
    /// Item 44: the capacity cap holds until a probe moves it, instead of aging out after
    /// `capacity_max_age`
    pub probe: bool,
    /// Quiet at the capacity cap (every viewer's RTT within `rtt_quiet`, NACKs under
    /// `nack_clean`) this long before a probe; doubled after each failed probe up to
    /// `probe_wait_max`, back to this after one that passed
    pub probe_wait: Duration,
    pub probe_wait_max: Duration,
    /// A probe raises the target by this share
    pub probe_step: f64,
    /// It passes with this many reports in a row quiet after it started (and at least
    /// `probe_min` after), fails on a report with the RTT over `rtt_rise_clean`, and gives up
    /// after `probe_timeout`
    pub probe_reports: usize,
    pub probe_min: Duration,
    pub probe_timeout: Duration,
    /// Item 45: NACKs count only with the browser losing `nack_clean` or more by its
    /// cumulative count over each of its last two report intervals, or the RTT over its
    /// baseline by more than `rtt_rise_clean` (otherwise as much as it lost): reordering makes
    /// the browser NACK packets that then arrive
    pub nack_needs_corroboration: bool,
    /// Item 51: an IDR before the browser's PLI when a report loses 5% and resends are refused
    /// as too old (`proactive_idr`; None: only on a PLI, as before). Not the controller's: the
    /// serve loop runs it beside it
    pub proactive_idr: Option<crate::proactive_idr::Rule>,
    /// An RTT older than this is no evidence of a queue: for the capacity, the NACKs'
    /// corroboration and the quiet before a probe (None: any age)
    pub evidence_rtt_for: Option<Duration>,
    /// A decrease for one RTT is undone if the RTT before it and the next one are under this over
    /// the baseline, with nothing lost (None: never)...
    pub undo_rtt_under: Option<Duration>,
    /// ...but not within this long of the last one undone: that decrease stays
    pub undo_apart: Duration,
    /// This long at the capacity cap without a decrease or a probe, the next probe is lenient: a
    /// single RTT peak neither restarts the quiet time nor fails it (None: never lenient)
    pub lenient_probe_after: Option<Duration>,
    /// A lenient probe fails on one RTT this far over the baseline; or on one over `rtt_rise_clean`
    /// after one over `rtt_quiet`, or in a report that lost `nack_clean`
    pub lenient_probe_fails: Duration,
    /// The capacity a decrease records is discarded if its viewer's next RTT, [`RTT_VALID_FOR`]
    /// later at most, is under `rtt_rise_clean` over the baseline: no queue was there (false: it
    /// stays)...
    pub capacity_provisional: bool,
    /// ...but not within this long of the last one discarded: that capacity stays until a probe
    /// passes or a congestion measures the link again
    pub discard_apart: Duration,
    /// Nothing is recorded with the peak sent (without keyframes) under `app_limited_share` of the
    /// target: what got through is what the content needed, not what the link carries
    pub capacity_needs_filling: bool,
    /// The RTT baseline takes the lowest RTT of a tick's reports (false: the newest, as at f566206)
    pub baseline_takes_lowest: bool,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            decrease_factor: 0.85,
            hold_after_decrease: Duration::from_secs(2),
            increase_per_second: 0.05,
            first_increase_per_second: 0.06,
            fast_start: Some(FastStart {
                factor: 1.25,
                up_to: 0.75,
                lasts: Duration::from_secs(15),
            }),
            nack_congested: 0.05,
            nack_clean: 0.02,
            nack_window: Duration::from_secs(2),
            rtt_rise_congested: Duration::from_millis(100),
            rtt_step_congested: Duration::from_millis(80),
            rtt_rise_clean: Duration::from_millis(50),
            rtt_unclean_for: Some(RTT_VALID_FOR),
            rtt_baseline_window: Duration::from_secs(30),
            jitter_factor: 4.0,
            jitter_rise: Duration::from_millis(15),
            jitter_baseline_window: Duration::from_secs(30),
            jitter_baseline_after: Duration::from_secs(10),
            report_loss_congested: 0.10,
            rtt_persistence: 1,
            rtt_persistence_after_keyframe: 2,
            keyframe_rtt_window: Duration::from_secs(3),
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
            sending_factor: crate::send_pacer::DEFAULT_PACER_FACTOR,
            capacity_memory: true,
            capacity_share: 0.9,
            capacity_max_age: Duration::from_secs(60),
            capacity_near: 0.85,
            slow_increase_per_second: 0.01,
            capacity_episode: Duration::from_secs(5),
            boost_needs_clean_rtt: true,
            rtt_quiet: Duration::from_millis(30),
            capacity_needs_queue: true,
            probe: true,
            probe_wait: Duration::from_secs(10),
            probe_wait_max: Duration::from_secs(40),
            probe_step: 0.25,
            probe_reports: 2,
            probe_min: Duration::from_secs(2),
            probe_timeout: Duration::from_secs(5),
            nack_needs_corroboration: true,
            proactive_idr: Some(crate::proactive_idr::Rule::default()),
            evidence_rtt_for: Some(RTT_VALID_FOR),
            undo_rtt_under: Some(Duration::from_millis(50)),
            undo_apart: Duration::from_secs(30),
            lenient_probe_after: Some(Duration::from_secs(30)),
            lenient_probe_fails: Duration::from_millis(100),
            capacity_provisional: true,
            discard_apart: Duration::from_secs(30),
            capacity_needs_filling: true,
            baseline_takes_lowest: true,
        }
    }
}

impl Tuning {
    /// As before the first Wi-Fi session (9aa5527): every decrease stays, an RTT of any age is
    /// evidence of a queue, every probe strict. For the rate simulator's comparisons.
    pub fn before_wifi() -> Self {
        Self {
            evidence_rtt_for: None,
            undo_rtt_under: None,
            lenient_probe_after: None,
            ..Self::before_wifi_2()
        }
    }

    /// As before the second Wi-Fi session (aa7c515): a capacity recorded stays until a probe passes.
    /// For the rate simulator's comparisons.
    pub fn before_wifi_2() -> Self {
        Self {
            capacity_provisional: false,
            capacity_needs_filling: false,
            ..Self::before_fast_start()
        }
    }

    /// As at f566206: of the RTTs a tick's reports brought, the baseline takes the newest. For the
    /// rate simulator's comparisons.
    pub fn before_lowest_rtt() -> Self {
        Self {
            baseline_takes_lowest: false,
            ..Self::default()
        }
    }

    /// As at 88301e6: the first climb by 6% of the ceiling per second. For the rate simulator's
    /// comparisons.
    pub fn before_fast_start() -> Self {
        Self {
            fast_start: None,
            ..Self::default()
        }
    }

    /// As at item 52 (49082ba): the IDR before the browser's PLI only at a loss of 10%, the climb
    /// stopped only by an RTT 50 ms over its baseline. For the rate simulator's comparisons.
    pub fn item_52() -> Self {
        Self {
            rtt_unclean_for: None,
            proactive_idr: Some(crate::proactive_idr::Rule {
                loss: 0.10,
                low_loss: None,
                ..crate::proactive_idr::Rule::default()
            }),
            ..Self::before_wifi()
        }
    }

    /// As at item 50 (cddcc06): no IDR before the browser's PLI. For the rate simulator's
    /// comparisons.
    pub fn item_50() -> Self {
        Self {
            proactive_idr: None,
            ..Self::item_52()
        }
    }

    /// The controller as it was at item 42 (bc81132): the capacity memory of item 40 a, every
    /// decrease for congestion recorded, the cap aging out after 60 s, no probe. For the rate
    /// simulator's comparisons.
    pub fn item_42() -> Self {
        Self {
            capacity_needs_queue: false,
            probe: false,
            ..Self::item_44()
        }
    }

    /// The controller as it was at item 44 (2036b8e): every NACK counts, corroborated or not.
    pub fn item_44() -> Self {
        Self {
            nack_needs_corroboration: false,
            ..Self::item_50()
        }
    }
}

/// One viewer's link over the last interval (about a second).
///
/// The browser reports every 0.5-1.5 s, so about one interval in seven has two reports or more.
/// What a report says about its own interval or at its own time is taken from every one of them
/// ([`Self::with_reports`]); what is cumulative, from the last.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sample {
    pub at: Duration,
    /// Packets sent in the interval (new ones, not resends)
    pub packets_sent: u64,
    /// Their bytes (RTP payload)
    pub bytes_sent: u64,
    /// Distinct packets the browser's NACKs asked for in the interval
    pub packets_asked: u64,
    /// A receiver report came in the interval...
    pub new_report: bool,
    /// ...and how many: the fields after the keyframes' are theirs
    pub reports: u32,
    /// An IDR started leaving in the interval
    pub keyframe: bool,
    /// Bytes of keyframe packets (SPS, PPS, IDR slices) among `bytes_sent`
    pub keyframe_bytes: u64,
    /// The newest RTT the interval's reports brought (one that echoes the same sender report as
    /// the one before brings none)
    pub rtt: Option<Duration>,
    /// The lowest of the RTTs they brought, for the baseline (None: `rtt` was the only one known)
    pub rtt_lowest: Option<Duration>,
    /// How long before `at` its report came, and whether that was not the last one
    pub rtt_age: Duration,
    pub rtt_from_earlier: bool,
    /// The last report's (a running mean)
    pub jitter: Option<Duration>,
    /// The highest loss fraction of the reports (0..=1), each over its own interval
    pub report_loss: Option<f64>,
    /// Packets the browser got between the previous sample's report and this one's (the
    /// highest sequence number's advance less the losses), and the time between the reports
    pub received: Option<(u64, Duration)>,
    /// Packets the browser expected over the same reports (the highest sequence number's
    /// advance): with `received`, what it lost by its own count, which a packet reordered and
    /// late at one report does not raise once it came by the next (the report's loss fraction
    /// does)
    pub expected: Option<u64>,
    /// That loss by the browser's own count (0..=1) over each of the last two report intervals
    /// that ended in this one, the older first (none: taken from `received` and `expected`, for
    /// a sample read from an older log)
    pub interval_losses: [Option<f64>; 2],
}

/// What a receiver report said, and when it came (on the controller's clock).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReportPoint {
    pub at: Duration,
    /// None if it echoes the same sender report as the one before
    pub rtt: Option<Duration>,
    pub jitter: Duration,
    /// Over its own interval, 0..=1
    pub fraction_lost: f64,
    /// Cumulative: the extended highest sequence number received, the packets lost in all
    pub highest: u32,
    pub total_lost: i64,
}

impl ReportPoint {
    /// The packets expected since report `a` (the highest sequence number's advance) and those
    /// that got through (less the losses counted in between: resends that arrived count, as they
    /// took the link too), and the time; None if this one is not after `a`.
    fn since(&self, a: &Self) -> Option<(u64, u64, Duration)> {
        let over = self.at.checked_sub(a.at).filter(|d| !d.is_zero())?;
        let expected = u64::from(self.highest.wrapping_sub(a.highest));
        let received = expected as i64 - (self.total_lost - a.total_lost);
        Some((expected, u64::try_from(received).unwrap_or(0), over))
    }
}

impl Sample {
    /// With what the `count` reports of its interval say: `reports` are they, the oldest first (the
    /// latest of them if not all were kept), `before` the last one before the interval.
    pub fn with_reports(
        self,
        before: Option<ReportPoint>,
        reports: &[ReportPoint],
        count: u32,
    ) -> Self {
        let Some(last) = reports.last() else {
            return self;
        };
        let newest_rtt = reports.iter().rposition(|r| r.rtt.is_some());
        let whole = before.and_then(|before| last.since(&before));
        let mut interval_losses = [None; 2];
        let mut previous = before;
        for report in reports {
            if let Some((expected, received, _)) = previous.and_then(|p| report.since(&p))
                && expected > 0
            {
                let lost = (1.0 - received as f64 / expected as f64).max(0.0);
                interval_losses = [interval_losses[1], Some(lost)];
            }
            previous = Some(*report);
        }
        Self {
            new_report: true,
            reports: count,
            rtt: newest_rtt.and_then(|i| reports[i].rtt),
            rtt_lowest: reports.iter().filter_map(|r| r.rtt).min(),
            rtt_age: newest_rtt.map_or(Duration::ZERO, |i| self.at.saturating_sub(reports[i].at)),
            rtt_from_earlier: newest_rtt.is_some_and(|i| i + 1 < reports.len()),
            jitter: Some(last.jitter),
            report_loss: reports.iter().map(|r| r.fraction_lost).reduce(f64::max),
            received: whole.map(|(_, received, over)| (received, over)),
            expected: whole.map(|(expected, _, _)| expected),
            interval_losses,
            ..self
        }
    }
}

/// How a viewer's link looks now, from best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Condition {
    Clean,
    /// No report with an RTT yet: no climbing
    Unmeasured,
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
    /// The RTT rose this much from the previous report's
    RttStep {
        from: Duration,
        to: Duration,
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
            Signal::RttStep { from, to } => {
                write!(f, "RTT rose from {:.0} ms to {:.0} ms", ms(from), ms(to))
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
    /// New reports in a row with an RTT signal, and the latest one; the same for the jitter
    rtt_streak: u32,
    last_rtt_signal: Option<Signal>,
    delay_streak: u32,
    last_delay: Option<Signal>,
    /// The latest report's delay signals already cost a decrease: one report, one decrease
    delay_spent: bool,
    /// Reports in a row the latest RTT signal needs (more after a keyframe)
    rtt_required: u32,
    /// The latest RTT came within the NACK window of a keyframe: under the congested rise it
    /// is our own IDR's burst, not a queue that grows
    rtt_after_keyframe: bool,
    /// When the latest sample with a keyframe came
    last_keyframe: Option<Duration>,
    /// The previous sample's time, for the rate of each sample
    last_at: Option<Duration>,
    /// Each recent sample's interval (with `recent`)
    intervals: VecDeque<Duration>,
    /// The last report or NACK (the first sample counts as one: the viewer just joined)
    last_feedback: Duration,
    /// The latest report's values, for the clean check between reports (the RTT: the latest one
    /// that a report brought, and when)
    last_rtt: Option<Duration>,
    last_rtt_at: Duration,
    /// The latest two RTTs: the sample they came in, how far over the baseline (the older first)
    rises: VecDeque<(Duration, Duration)>,
    last_jitter: Option<Duration>,
    last_report_loss: Option<f64>,
    /// The reports of the last 10 s: when, their RTT, the NACKed share then
    reports: VecDeque<(Duration, Option<Duration>, f64)>,
    /// What the browser lost over each of its last two report intervals, by its cumulative
    /// count
    interval_losses: VecDeque<f64>,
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
            rtt_streak: 0,
            last_rtt_signal: None,
            delay_streak: 0,
            last_delay: None,
            delay_spent: false,
            rtt_required: 1,
            rtt_after_keyframe: false,
            last_keyframe: None,
            last_at: None,
            intervals: VecDeque::new(),
            last_feedback: joined,
            last_rtt: None,
            last_rtt_at: Duration::ZERO,
            rises: VecDeque::with_capacity(2),
            last_jitter: None,
            last_report_loss: None,
            reports: VecDeque::new(),
            interval_losses: VecDeque::new(),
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
        if sample.keyframe {
            self.last_keyframe = Some(sample.at);
        }
        let interval = self
            .last_at
            .map_or(Duration::ZERO, |last| sample.at.saturating_sub(last));
        self.last_at = Some(sample.at);
        self.recent.push_back(sample);
        self.intervals.push_back(interval);
        while self
            .recent
            .front()
            .is_some_and(|s| sample.at.saturating_sub(s.at) >= tuning.nack_window)
        {
            self.recent.pop_front();
            self.intervals.pop_front();
        }
        // Every report interval that ended in the sample, not the sample as one: the NACKs'
        // corroboration needs two in a row
        let whole = || {
            let ((received, _), expected) = sample.received.zip(sample.expected)?;
            (expected > 0).then(|| (1.0 - received as f64 / expected as f64).max(0.0))
        };
        let mut losses = sample.interval_losses;
        if losses == [None; 2] {
            losses[1] = whole();
        }
        for loss in losses.into_iter().flatten() {
            if self.interval_losses.len() == 2 {
                self.interval_losses.pop_front();
            }
            self.interval_losses.push_back(loss);
        }
        if sample.new_report {
            self.rtt_base.expire(sample.at, tuning.rtt_baseline_window);
            self.jitter_base
                .expire(sample.at, tuning.jitter_baseline_window);
            // The jitter baseline takes the jitter of clean reports only (RTT clean against the
            // baseline before this report, NACKs under the clean share)
            let rtt_clean = sample
                .rtt
                .is_none_or(|rtt| clean_rtt(rtt, self.rtt_base.min(), tuning));
            let clean_report = rtt_clean && self.nacks(tuning) < tuning.nack_clean;
            // The RTT baseline is the lowest of every report's RTT over its window: a report
            // without an RTT says nothing
            if let Some(rtt) = sample.rtt {
                let lowest = sample.rtt_lowest.filter(|_| tuning.baseline_takes_lowest);
                let lowest = lowest.map_or(rtt, |lowest| lowest.min(rtt));
                self.rtt_base
                    .push(sample.at, lowest, tuning.rtt_baseline_window);
                let base = self.rtt_base.min().unwrap_or(rtt);
                if self.rises.len() == 2 {
                    self.rises.pop_front();
                }
                self.rises.push_back((sample.at, rtt.saturating_sub(base)));
            }
            if let Some(jitter) = sample.jitter
                && clean_report
                && sample.at >= self.joined + tuning.jitter_baseline_after
            {
                self.jitter_base
                    .push(sample.at, jitter, tuning.jitter_baseline_window);
            }
            // Only a new report moves the streaks: the same report seen twice is one
            self.delay_spent = false;
            // A keyframe's burst explains an RTT rise only if the stream between keyframes fits
            // through: when the P frames alone send more than gets through, the queue grows
            // whatever the IDR did
            let after_keyframe = self
                .last_keyframe
                .is_some_and(|k| sample.at.saturating_sub(k) <= tuning.keyframe_rtt_window)
                && !self.overrunning();
            self.rtt_required = if after_keyframe {
                tuning.rtt_persistence_after_keyframe
            } else {
                tuning.rtt_persistence
            };
            if sample.rtt.is_some() {
                self.rtt_after_keyframe = after_keyframe;
            }
            self.last_rtt_signal = self.rtt_signal(&sample, tuning);
            self.rtt_streak = if self.last_rtt_signal.is_some() {
                self.rtt_streak + 1
            } else {
                0
            };
            self.last_delay = self.jitter_signal(&sample, tuning);
            self.delay_streak = if self.last_delay.is_some() {
                self.delay_streak + 1
            } else {
                0
            };
            if sample.rtt.is_some() {
                self.last_rtt = sample.rtt;
                self.last_rtt_at = sample.at.saturating_sub(sample.rtt_age);
            }
            self.last_jitter = sample.jitter;
            self.last_report_loss = sample.report_loss;
            self.reports
                .push_back((sample.at, sample.rtt, self.nacks(tuning)));
            while self
                .reports
                .front()
                .is_some_and(|&(at, _, _)| sample.at.saturating_sub(at) > REPORTS_KEPT)
            {
                self.reports.pop_front();
            }
        }
    }

    /// How far the latest RTT is over its baseline (none without both, or with an RTT too old to
    /// say anything: [`Tuning::evidence_rtt_for`]).
    fn rtt_over_base(&self, tuning: &Tuning) -> Option<Duration> {
        if let Some((kept, at)) = tuning.evidence_rtt_for.zip(self.last_at)
            && at.saturating_sub(self.last_rtt_at) > kept
        {
            return None;
        }
        self.last_rtt
            .zip(self.rtt_base.min())
            .map(|(rtt, base)| rtt.saturating_sub(base))
    }

    /// The highest loss of the receiver reports in the NACK window (each report's fraction).
    fn window_report_loss(&self) -> f64 {
        self.recent
            .iter()
            .filter_map(|s| s.report_loss)
            .fold(0.0, f64::max)
    }

    /// What the browser lost by its cumulative count (the expected packets less those
    /// received) over each of its last two report intervals, the lower of the two; the
    /// reports' highest fraction over the NACK window without the counts. A packet reordered
    /// past one report counts lost in that interval and found in the next: one interval alone
    /// says nothing (I1 at 4 Mbit/s: ~10 packets late at a report, up to 4% of a short
    /// interval).
    fn settled_loss(&self) -> f64 {
        if self.interval_losses.len() < 2 {
            return if self.interval_losses.is_empty() {
                self.window_report_loss()
            } else {
                0.0
            };
        }
        self.interval_losses
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min)
    }

    /// Whether a queue stands behind the latest signals: the RTT over its baseline by more than
    /// `rtt_rise_clean`, or by more than `rtt_quiet` with the reports losing `nack_clean` (a
    /// queue that overflowed). Loss with the RTT at its baseline is not the link's capacity (J:
    /// bursts of loss on a link with room).
    fn queue_evidence(&self, tuning: &Tuning) -> bool {
        self.rtt_over_base(tuning).is_some_and(|over| {
            over > tuning.rtt_rise_clean
                || (over > tuning.rtt_quiet && self.window_report_loss() >= tuning.nack_clean)
        })
    }

    /// The NACKed share as the rules read it. With `nack_needs_corroboration`, NACKs count
    /// only with the browser losing `nack_clean` or more by its cumulative count over each of
    /// its last two report intervals ([`Self::settled_loss`]), or the RTT over its baseline by
    /// more than `rtt_rise_clean`; otherwise only as much as the browser lost: a packet that a
    /// later one overtakes is asked for, then arrives (I1, delay 50 ms ± 20 ms: 74.6% of the
    /// packets NACKed in the netem run of 2026-12-17, nothing lost).
    /// Not the reports' loss fraction: a packet still late at a report counts lost in it, ~2.5%
    /// at 4 Mbit/s on I1. Not the RTT 30 ms over its baseline: I1's jitter alone spreads it 39
    /// ms (base+30 made 85 decreases in 10 runs in the rate simulator).
    fn nacks(&self, tuning: &Tuning) -> f64 {
        let share = self.nack_share();
        if !tuning.nack_needs_corroboration {
            return share;
        }
        let loss = self.settled_loss();
        let delay = self
            .rtt_over_base(tuning)
            .is_some_and(|over| over > tuning.rtt_rise_clean);
        if loss >= tuning.nack_clean || delay {
            share
        } else {
            share.min(loss)
        }
    }

    /// Quiet: NACKs under the clean share, and the RTT within `rtt_quiet` of its baseline (or too
    /// old to say). `lenient`: only two RTTs in a row over `rtt_rise_clean` are not quiet.
    fn quiet(&self, tuning: &Tuning, lenient: bool) -> bool {
        let rtt = if lenient {
            !self.two_high(tuning)
        } else {
            self.rtt_over_base(tuning)
                .map_or(tuning.evidence_rtt_for.is_some(), |over| {
                    over <= tuning.rtt_quiet
                })
        };
        self.last_rtt.is_some() && rtt && self.nacks(tuning) < tuning.nack_clean
    }

    /// The latest two RTTs, 3 s apart at most, both `rtt_rise_clean` or more over the baseline.
    fn two_high(&self, tuning: &Tuning) -> bool {
        self.rises.len() == 2
            && self.rises[1].0.saturating_sub(self.rises[0].0) <= RTT_VALID_FOR
            && self.rises.iter().all(|r| r.1 >= tuning.rtt_rise_clean)
            && self.rtt_over_base(tuning).is_some()
    }

    /// No sign of trouble, for another viewer's decrease to be undone: not congested, a recent RTT
    /// under `under` over the baseline, losses and NACKs under the clean share.
    fn calm(&self, under: Duration, now: Duration, tuning: &Tuning) -> bool {
        self.condition(now, tuning).0 != Condition::Congested
            && self.rtt_over_base(tuning).is_none_or(|over| over < under)
            && self.window_report_loss() < tuning.nack_clean
            && self.nack_share() < tuning.nack_clean
    }

    /// Whether the RTT that lowers the rate stands alone: the one before it under `under` over the
    /// baseline, and no loss reported in the NACK window.
    fn lone_peak(&self, under: Duration, tuning: &Tuning) -> bool {
        (self.rises.len() < 2 || self.rises[0].1 < under)
            && self.window_report_loss() < tuning.nack_clean
    }

    /// Whether the reports since a lenient probe started (their RTTs and NACKs) show a queue.
    fn probe_queue(&self, since: &[(Option<Duration>, f64)], tuning: &Tuning) -> Option<Signal> {
        let base = self.rtt_base.min()?;
        let rtts: Vec<Duration> = since.iter().filter_map(|&(rtt, _)| rtt).collect();
        let over = |rtt: Duration, rise: Duration| rtt >= base + rise;
        let lossy = self
            .last_report_loss
            .is_some_and(|l| l >= tuning.nack_clean);
        let queued = |i: usize| {
            over(rtts[i], tuning.lenient_probe_fails)
                || (over(rtts[i], tuning.rtt_rise_clean)
                    && ((i > 0 && over(rtts[i - 1], tuning.rtt_quiet))
                        || (i + 1 == rtts.len() && lossy)))
        };
        let i = (0..rtts.len()).find(|&i| queued(i))?;
        Some(Signal::Rtt {
            now: rtts[i],
            baseline: base,
        })
    }

    /// Why it is not quiet, for the log.
    fn loudness(&self, tuning: &Tuning) -> Option<Signal> {
        let nacks = self.nacks(tuning);
        if nacks >= tuning.nack_clean {
            return Some(Signal::Nacks(nacks));
        }
        let (now, baseline) = self.last_rtt.zip(self.rtt_base.min())?;
        Some(Signal::Rtt { now, baseline })
    }

    /// Whether the stream without its keyframes sends 5% or more over what got through (the
    /// latest two reports' measure): a queue that grows on its own.
    fn overrunning(&self) -> bool {
        let seconds: f64 = self.intervals.iter().map(Duration::as_secs_f64).sum();
        let Some((delivered, _, _)) = self.delivered() else {
            return false;
        };
        let without_keyframes: u64 = self
            .recent
            .iter()
            .zip(&self.intervals)
            .filter(|(_, i)| !i.is_zero())
            .map(|(s, _)| s.bytes_sent.saturating_sub(s.keyframe_bytes))
            .sum();
        seconds > 0.0 && without_keyframes as f64 * 8.0 / seconds > delivered * 1.05
    }

    /// What the viewer got, bit/s, with the rate sent over the window and the share lost: from
    /// the latest two reports, the packets that got through between them (the highest sequence
    /// number's advance less the losses) at the window's mean packet size; before two reports,
    /// the rate sent less the share lost (the NACKed share or the report's loss, the higher).
    /// The reports see the link's own pace: a queue that grows without loss still delivers only
    /// what the link carries, while the rate sent is over it; and the latest interval alone,
    /// not the window, so a link that just dropped (H) is measured after the drop.
    fn delivered(&self) -> Option<(f64, f64, f64)> {
        self.delivered_since(None)
    }

    /// [`Self::delivered`] measured by the reports, and only from a report that came after
    /// `after` if given (`None` otherwise).
    fn delivered_since(&self, after: Option<Duration>) -> Option<(f64, f64, f64)> {
        let seconds: f64 = self.intervals.iter().map(Duration::as_secs_f64).sum();
        if seconds <= 0.0 {
            return None;
        }
        let (packets, bytes) = self
            .recent
            .iter()
            .zip(&self.intervals)
            .filter(|(_, i)| !i.is_zero())
            .fold((0, 0), |(p, b), (s, _)| {
                (p + s.packets_sent, b + s.bytes_sent)
            });
        let sent = bytes as f64 * 8.0 / seconds;
        let lost = self
            .nack_share()
            .max(self.last_report_loss.unwrap_or(0.0))
            .clamp(0.0, 1.0);
        let latest = self
            .recent
            .iter()
            .rev()
            .find_map(|s| s.received.map(|r| (s.at, r)));
        if let Some(after) = after
            && latest.is_none_or(|(at, _)| at <= after)
        {
            return None;
        }
        let delivered = if let Some((_, (received, over))) = latest
            && !over.is_zero()
            && packets > 0
        {
            let packet_bits = bytes as f64 * 8.0 / packets as f64;
            received as f64 * packet_bits / over.as_secs_f64()
        } else {
            sent * (1.0 - lost)
        };
        Some((delivered, sent, lost))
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

    /// Whether `sample`'s RTT shows congestion: 100 ms or more over the baseline, or a rise of
    /// 80 ms or more from the previous report's RTT.
    fn rtt_signal(&self, sample: &Sample, tuning: &Tuning) -> Option<Signal> {
        let now = sample.rtt?;
        if let Some(baseline) = self.rtt_base.min()
            && now >= baseline + tuning.rtt_rise_congested
        {
            return Some(Signal::Rtt { now, baseline });
        }
        let from = self.last_rtt?;
        (now >= from + tuning.rtt_step_congested).then_some(Signal::RttStep { from, to: now })
    }

    /// Whether `sample` shows a jitter rise against the baseline: 4 x its baseline and 15 ms
    /// over it, if the RTT is also 50 ms over its baseline or NACKs ask for the clean share or
    /// more (never the jitter alone).
    fn jitter_signal(&self, sample: &Sample, tuning: &Tuning) -> Option<Signal> {
        let rtt = sample.rtt.zip(self.rtt_base.min());
        let backed = rtt.is_some_and(|(now, baseline)| now >= baseline + tuning.rtt_rise_clean)
            || self.nacks(tuning) >= tuning.nack_clean;
        if let Some((now, baseline)) = sample.jitter.zip(self.jitter_base.median())
            && backed
            && now.as_secs_f64() >= baseline.as_secs_f64() * tuning.jitter_factor
            && now >= baseline + tuning.jitter_rise
        {
            return Some(Signal::Jitter { now, baseline });
        }
        None
    }

    /// Whether the RTT is clean: within 50 ms of its baseline, or under the congested rise
    /// right after a keyframe (our own IDR's burst through the link: it says nothing about the
    /// stream between keyframes); no RTT yet: nothing says otherwise.
    fn rtt_is_clean(&self, tuning: &Tuning) -> bool {
        let base = self.rtt_base.min();
        self.last_rtt.is_none_or(|rtt| {
            clean_rtt(rtt, base, tuning)
                || (self.rtt_after_keyframe
                    && base.is_none_or(|base| rtt < base + tuning.rtt_rise_congested))
        })
    }

    /// Whether the latest RTT lets the target climb at `now` ([`Tuning::rtt_unclean_for`]).
    fn rtt_lets_climb(&self, now: Duration, tuning: &Tuning) -> bool {
        match tuning.rtt_unclean_for {
            Some(kept) => {
                now.saturating_sub(self.last_rtt_at) > kept
                    || self
                        .rtt_over_base(tuning)
                        .is_none_or(|over| over < tuning.rtt_quiet)
            }
            None => self.rtt_is_clean(tuning),
        }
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
        let nacks = self.nacks(tuning);
        if nacks >= tuning.nack_congested {
            return (Condition::Congested, Some(Signal::Nacks(nacks)));
        }
        if !self.delay_spent
            && self.rtt_streak >= self.rtt_required
            && let Some(signal) = self.last_rtt_signal
        {
            return (Condition::Congested, Some(signal));
        }
        if !self.delay_spent
            && self.delay_streak >= tuning.delay_persistence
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
        match rtt.filter(|_| !self.rtt_lets_climb(now, tuning)) {
            _ if nacks >= tuning.nack_clean => (Condition::Neither, Some(Signal::Nacks(nacks))),
            Some((now, baseline)) => (Condition::Neither, Some(Signal::Rtt { now, baseline })),
            // No RTT yet: nothing says the link has room (E2, 2026-12-15, climbed at 1.8 s
            // with no RTT and its first one came at 346 ms)
            None if self.last_rtt.is_none() => (Condition::Unmeasured, None),
            None => (Condition::Clean, None),
        }
    }
}

/// The reports a viewer keeps, for a probe's verdict.
const REPORTS_KEPT: Duration = Duration::from_secs(10);

/// What the controller did at a tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Lowered the target, because of this viewer and signal
    Decrease {
        viewer: u32,
        signal: Signal,
    },
    /// The last decrease undone: one RTT alone was high, and this one is not
    Undone(Undone),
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
    /// Raised the target past the capacity cap for a probe
    Probe,
    /// A probe failed (or gave up): the target is back where it was before it
    ProbeEnded,
    Hold,
}

/// A decrease for one RTT, undone ([`Tuning::undo_rtt_under`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Undone {
    pub viewer: u32,
    /// The RTT that lowered the rate, the next one, and the baseline
    pub peak: Duration,
    pub next: Duration,
    pub baseline: Duration,
    /// How long after the decrease, and the target it had left
    pub after: Duration,
    pub from_bps: f64,
}

/// A probe past the capacity cap (item 44): started, passed (the cap moves up), failed, put off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProbeEvent {
    /// After `quiet` at the cap, the target from `from_bps` to `to_bps`; `lenient`: single RTT
    /// peaks did not count, and will not
    Started {
        from_bps: f64,
        to_bps: f64,
        quiet: Duration,
        lenient: bool,
    },
    /// The quiet time at the cap starts again after `quiet` of it ([`PUT_OFF_REPORTED`] or more),
    /// because of this viewer's signal (none: the target is no longer at the cap)
    PutOff {
        cause: Option<(u32, Signal)>,
        quiet: Duration,
    },
    /// Every viewer quiet in its reports since, at `to_bps` (the viewers got `delivered_bps`,
    /// the lowest of them): the cap is gone, the target climbs from there
    Passed { to_bps: f64, delivered_bps: f64 },
    /// `viewer`'s `signal` (none: no verdict in time): back to `back_to_bps`; the capacity
    /// recorded if a queue showed; the next probe after `next_wait` quiet at the cap
    Failed {
        viewer: u32,
        signal: Option<Signal>,
        back_to_bps: f64,
        capacity: Option<CapacityEstimate>,
        next_wait: Duration,
    },
}

/// A quiet time shorter than this that starts again is not reported.
pub const PUT_OFF_REPORTED: Duration = Duration::from_secs(5);

/// A probe under way.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Probe {
    started: Duration,
    from: f64,
    to: f64,
    lenient: bool,
}

/// What a decrease that may be undone replaced.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Undoable {
    viewer: u32,
    at: Duration,
    peak: Duration,
    target_bps: f64,
    capacity: Option<(f64, Duration)>,
    last_decrease: Option<Duration>,
    undisturbed_since: Duration,
    /// With a lenient probe waiting: a peak alone does not break its quiet time
    quiet_at_cap_since: Option<Duration>,
}

/// A capacity that its viewer's next RTT may discard ([`Tuning::capacity_provisional`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Provisional {
    viewer: u32,
    at: Duration,
    /// The capacity before it
    before: Option<(f64, Duration)>,
}

/// A capacity discarded: the RTT that showed no queue, and the baseline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Discarded {
    pub viewer: u32,
    pub next: Duration,
    pub baseline: Duration,
    /// The cap in force again, if there was one
    pub cap_bps: Option<f64>,
}

/// What the viewers' reports since a probe started say.
enum ProbeVerdict {
    Continue,
    Passed {
        delivered: f64,
    },
    Failed {
        viewer: u32,
        signal: Option<Signal>,
        queue: bool,
    },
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
    /// 60 s application-limited in all: the target goes to min(target, [`FREEZE_EXPIRY_BPS`])
    Expired,
}

/// Why the first, faster climb is over ([`Tuning::fast_start`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FastStartEnd {
    /// The first sign of trouble in a viewer's link, congested or not yet
    Signal { viewer: u32, signal: Signal },
    /// The target got to [`FastStart::up_to`] of the ceiling
    Reached,
    /// It lasted [`FastStart::lasts`]
    Time,
}

impl std::fmt::Display for FastStartEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Signal { viewer, signal } => write!(f, "viewer {viewer}: {signal}"),
            Self::Reached => write!(f, "far enough up, the usual climb goes on"),
            Self::Time => write!(f, "its time is up"),
        }
    }
}

/// The first climb, while it is the faster one.
#[derive(Debug, Clone, Copy)]
struct FastClimb {
    rule: FastStart,
    /// When it multiplied the target first, and last
    started: Option<Duration>,
    stepped: Duration,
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
    /// the clean and congested shares, or the RTT 30 ms or more over its baseline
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
    /// Every viewer clean, but the climb stops at `cap_bps`: the target that sends 0.9 of
    /// what the link delivered (`estimate_bps`) at the last congestion
    Capacity { cap_bps: f64, estimate_bps: f64 },
    /// This viewer has sent no report with an RTT yet
    NoRtt { viewer: u32 },
    /// A probe is under way: waiting for the viewers' reports
    Probing,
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
            Signal::RttStep { .. } => 5,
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
            HoldReason::Capacity { .. } => (9, 0),
            HoldReason::NoRtt { .. } => (10, 0),
            HoldReason::Probing => (11, 0),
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
            HoldReason::Capacity {
                cap_bps,
                estimate_bps,
            } => write!(
                f,
                "capacity cap {} kbit/s (sends 0.9 of the {} kbit/s delivered at the last \
                 congestion)",
                kbit(*cap_bps),
                kbit(*estimate_bps)
            ),
            HoldReason::NoRtt { viewer } => write!(f, "viewer {viewer}: no RTT yet"),
            HoldReason::Probing => write!(f, "probing: waiting for the reports"),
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
    /// Set on the tick a decrease for congestion measured the link (capacity memory)
    pub capacity: Option<CapacityEstimate>,
    /// Set on the tick the last decrease's capacity turned out to have no queue behind it
    pub discarded: Option<Discarded>,
    /// Set on the tick a probe starts, passes, fails or is put off
    pub probe: Option<ProbeEvent>,
    /// Set on a decrease for one RTT alone that stays for another having been undone this long ago
    pub stays: Option<Duration>,
    /// Set on the tick the faster first climb is over
    pub fast_start_over: Option<FastStartEnd>,
    /// The target is at the floor or the ceiling
    pub at_limit: bool,
}

/// What a decrease for congestion measured: the rate the viewer got, and the climb's cap from
/// it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapacityEstimate {
    /// The estimate kept: what the viewer got (the highest of this congestion's decreases)
    pub delivered_bps: f64,
    /// This decrease's measure: the rate sent over the last 2 s and the share lost
    pub sent_bps: f64,
    pub lost: f64,
    /// The target the climb stops at, until a probe passes or a congestion measures the link again
    pub cap_bps: f64,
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
    /// Capacity memory: what the link delivered at the last congestion, and when it was
    /// last measured
    capacity: Option<(f64, Duration)>,
    /// The probe under way, the quiet time the next one waits for, and since when quiet at the
    /// capacity cap
    probe: Option<Probe>,
    probe_wait: Duration,
    quiet_at_cap_since: Option<Duration>,
    /// Since when without a decrease, a probe that ended, or a time without a cap
    undisturbed_since: Duration,
    /// The last decrease, while it may be undone, and when one last was
    undoable: Option<Undoable>,
    /// The last decrease's capacity, while it may be discarded, and when one last was
    provisional: Option<Provisional>,
    last_discarded: Option<Duration>,
    last_undone: Option<Duration>,
    /// The first climb while it is the faster one (None: over, for good)
    fast_climb: Option<FastClimb>,
}

impl RateController {
    /// Starts at the floor (or the ceiling, the `--bitrate`, if lower; never under the floor):
    /// nothing is known about the link before the first report.
    pub fn new(floor_bps: u32, ceiling_bps: u32, tuning: Tuning) -> Self {
        let ceiling = f64::from(ceiling_bps.max(floor_bps));
        Self {
            tuning,
            floor_bps: f64::from(floor_bps),
            ceiling_bps: ceiling,
            target_bps: f64::from(floor_bps).min(ceiling),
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
            capacity: None,
            probe: None,
            probe_wait: tuning.probe_wait,
            quiet_at_cap_since: None,
            undisturbed_since: Duration::ZERO,
            undoable: None,
            provisional: None,
            last_discarded: None,
            last_undone: None,
            fast_climb: tuning.fast_start.map(|rule| FastClimb {
                rule,
                started: None,
                stepped: Duration::ZERO,
            }),
        }
    }

    /// The same, starting at `bps`: what the rate simulator compares the faster first climb with.
    pub fn starting_at(self, bps: u32) -> Self {
        Self {
            target_bps: f64::from(bps).clamp(self.floor_bps, self.ceiling_bps),
            ..self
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
        let undone = self.undo(now);
        let discarded = self.discard_capacity(now);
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
        let mut fast_start_over = self.end_fast_climb(now, worst);
        let mut hold = None;
        let mut capacity = None;
        let mut probe_event = None;
        let mut stays = None;
        // A probe under way: its verdict comes before anything else (a failure goes back to
        // where the target was, not 0.85 of the probe)
        let verdict = self.probe.map(|p| (p, self.probe_verdict(p, now)));
        let mut action = match verdict {
            _ if undone.is_some() => undone.map_or(Action::Hold, Action::Undone),
            Some((_, ProbeVerdict::Continue)) => {
                hold = Some(HoldReason::Probing);
                Action::Hold
            }
            Some((p, ProbeVerdict::Passed { delivered })) => {
                // The link carries more than the cap said: it no longer holds, and the target
                // climbs as on any clean link until a congestion with a queue measures it again
                // (a cap moved 25% at a time, a probe every ~13 s, took up to 70 s to bring H
                // back from 1.6 to 3.5 Mbit/s)
                self.capacity = None;
                self.probe = None;
                self.probe_wait = tuning.probe_wait;
                probe_event = Some(ProbeEvent::Passed {
                    to_bps: p.to,
                    delivered_bps: delivered,
                });
                Action::Hold
            }
            Some((
                p,
                ProbeVerdict::Failed {
                    viewer,
                    signal,
                    queue,
                },
            )) => {
                self.target_bps = p.from;
                capacity = if queue {
                    self.measure_capacity(viewer, now)
                } else {
                    None
                };
                self.probe = None;
                self.probe_wait = (self.probe_wait * 2).min(tuning.probe_wait_max);
                self.last_decrease = Some(now);
                if let Some(signal) = signal {
                    self.spend_delay(viewer, signal);
                }
                probe_event = Some(ProbeEvent::Failed {
                    viewer,
                    signal,
                    back_to_bps: p.from,
                    capacity,
                    next_wait: self.probe_wait,
                });
                Action::ProbeEnded
            }
            None => match worst {
                Some((viewer, (Condition::Congested, Some(signal)))) => {
                    // Within the wait, a report since the decrease that still lost packets measured
                    // the link after it: if the target still sends over 0.9 of what got through,
                    // it goes there now (a measure, not another blind step: H, a link that dropped
                    // from 6 to 2.5 Mbit/s, measured half before the drop the first time)
                    let correction = if holding {
                        self.capacity_correction(viewer, now)
                    } else {
                        None
                    };
                    if let Some(c) = correction {
                        self.target_bps = c.cap_bps.max(self.floor_bps);
                        capacity = Some(c);
                        self.spend_delay(viewer, signal);
                        self.last_decrease = Some(now);
                        Action::Decrease { viewer, signal }
                    } else if holding {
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
                        (self.undoable, stays) = self.undoable(viewer, signal, now);
                        // A congestion (not a silence) measured the link: what the viewer got. The
                        // target goes no higher than what sends 0.9 of it, however far that is
                        if !matches!(signal, Signal::Silent(_)) {
                            let before = self.capacity;
                            capacity = self.remember_capacity(viewer, now);
                            if tuning.capacity_provisional && capacity.is_some() {
                                // (one still waiting for its RTT never held: back to what it replaced)
                                let before = self.provisional.map_or(before, |p| p.before);
                                let too_soon = self.last_discarded.is_some_and(|at| {
                                    now.saturating_sub(at) < tuning.discard_apart
                                });
                                self.provisional = (!too_soon).then_some(Provisional {
                                    viewer,
                                    at: now,
                                    before,
                                });
                            }
                        }
                        if let Some(c) = capacity {
                            lower = lower.min(c.cap_bps);
                        }
                        self.target_bps = lower.max(self.floor_bps);
                        self.spend_delay(viewer, signal);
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
                Some((viewer, (Condition::Unmeasured, _))) => {
                    hold = Some(HoldReason::NoRtt { viewer });
                    Action::Hold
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
                    // Capacity memory: up to the target that sends 0.9 of what the link delivered
                    // (for 60 s), slowly near it and, once it aged, past it
                    let mut per_second = if self.capacity.is_none() && self.last_decrease.is_none()
                    {
                        tuning.first_increase_per_second
                    } else {
                        tuning.increase_per_second
                    };
                    let mut capacity_cap = None;
                    if let Some((estimate, at)) = self.capacity {
                        let limit = self.capacity_cap(estimate);
                        if self.target_bps >= limit * tuning.capacity_near {
                            per_second = tuning.slow_increase_per_second;
                        }
                        // Without probes the cap ages out; with them it holds until one moves it
                        if tuning.probe || now.saturating_sub(at) < tuning.capacity_max_age {
                            capacity_cap = Some((limit, estimate));
                        }
                    }
                    let step = (self.ceiling_bps * per_second * elapsed.as_secs_f64())
                        .max(self.fast_step(now, elapsed));
                    let limit = capacity_cap.map_or(cap, |(limit, _)| cap.min(limit));
                    let raised = (self.target_bps + step).min(limit);
                    if raised > self.target_bps {
                        self.target_bps = raised;
                        Action::Increase
                    } else {
                        hold = Some(match capacity_cap {
                            _ if self.target_bps >= self.ceiling_bps => HoldReason::Ceiling,
                            Some((cap_bps, estimate_bps)) if cap_bps <= cap => {
                                HoldReason::Capacity {
                                    cap_bps,
                                    estimate_bps,
                                }
                            }
                            _ => HoldReason::ClimbCap {
                                cap_bps: cap,
                                peak_bps: peak,
                            },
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
            },
        };
        // Quiet at the capacity cap long enough: a probe past it. A long time there without one: only
        // a queue, not a single RTT peak (which also holds the climb), breaks the quiet
        if matches!(action, Action::Decrease { .. } | Action::ProbeEnded) || self.capacity.is_none()
        {
            self.undisturbed_since = now;
        }
        let lenient = self.lenient(now);
        let at_cap = match hold {
            Some(HoldReason::Capacity { .. }) => true,
            Some(HoldReason::NotClean {
                signal: Signal::Rtt { .. },
                ..
            }) if lenient => self
                .capacity
                .is_some_and(|(estimate, _)| self.target_bps >= self.capacity_cap(estimate) * 0.99),
            _ => false,
        };
        let loud = self
            .viewers
            .iter()
            .filter(|(_, v)| !v.ignored && !v.quiet(&tuning, lenient))
            .map(|(&id, _)| id)
            .min();
        let quiet = loud.is_none();
        if tuning.probe && self.probe.is_none() && at_cap && quiet {
            let since = *self.quiet_at_cap_since.get_or_insert(now);
            if now.saturating_sub(since) >= self.probe_wait && self.target_bps < self.ceiling_bps {
                let from = self.target_bps;
                let to = (from * (1.0 + tuning.probe_step)).min(self.ceiling_bps);
                self.target_bps = to;
                self.probe = Some(Probe {
                    started: now,
                    from,
                    to,
                    lenient,
                });
                self.quiet_at_cap_since = None;
                probe_event = Some(ProbeEvent::Started {
                    from_bps: from,
                    to_bps: to,
                    quiet: now.saturating_sub(since),
                    lenient,
                });
                hold = None;
                action = Action::Probe;
            }
        } else if undone.is_some() {
            // As before the decrease: the quiet time goes on from there
        } else if let Some(since) = self.quiet_at_cap_since.take()
            && now.saturating_sub(since) >= PUT_OFF_REPORTED
            && probe_event.is_none()
            && !matches!(action, Action::Decrease { .. })
        {
            let cause = match hold {
                Some(HoldReason::NotClean { viewer, signal }) => Some((viewer, signal)),
                _ => loud.and_then(|id| Some((id, self.viewers[&id].loudness(&tuning)?))),
            };
            probe_event = Some(ProbeEvent::PutOff {
                cause,
                quiet: now.saturating_sub(since),
            });
        }
        let floor = self.track_floor(now, worst);
        if let Some(climb) = self.fast_climb
            && self.target_bps >= self.ceiling_bps * climb.rule.up_to
        {
            self.fast_climb = None;
            fast_start_over = Some(FastStartEnd::Reached);
        }
        Decision {
            target_bps: self.target_bps(),
            action,
            floor,
            freeze,
            hold,
            silence,
            capacity,
            discarded,
            probe: probe_event,
            stays,
            fast_start_over,
            at_limit: self.target_bps <= self.floor_bps || self.target_bps >= self.ceiling_bps,
        }
    }

    /// Ends the faster first climb, for good, at the first sign of trouble (any viewer that is not
    /// clean, but for one with no RTT yet) or when its time is up. Before the action: this tick
    /// already does what any other would.
    fn end_fast_climb(
        &mut self,
        now: Duration,
        worst: Option<(u32, (Condition, Option<Signal>))>,
    ) -> Option<FastStartEnd> {
        let climb = self.fast_climb?;
        let silent = |viewer| {
            let last = self.viewers.get(&viewer).map(|v| v.last_feedback);
            Signal::Silent(now.saturating_sub(last.unwrap_or(now)))
        };
        let end = match worst {
            Some((viewer, (Condition::Uncertain, _))) => FastStartEnd::Signal {
                viewer,
                signal: silent(viewer),
            },
            Some((viewer, (Condition::Congested | Condition::Neither, Some(signal)))) => {
                FastStartEnd::Signal { viewer, signal }
            }
            _ if climb
                .started
                .is_some_and(|at| now.saturating_sub(at) >= climb.rule.lasts) =>
            {
                FastStartEnd::Time
            }
            _ => return None,
        };
        self.fast_climb = None;
        Some(end)
    }

    /// How much the faster first climb adds in a clean second: only with an RTT of every viewer
    /// since the last time it did (what that one brought has been seen).
    fn fast_step(&mut self, now: Duration, elapsed: Duration) -> f64 {
        let Some(climb) = self.fast_climb.as_mut() else {
            return 0.0;
        };
        let since = climb.started.map(|_| climb.stepped);
        let seen = self.viewers.values().filter(|v| !v.ignored).all(|v| {
            v.rises
                .back()
                .is_some_and(|&(at, _)| since.is_none_or(|since| at > since))
        });
        if !seen {
            return 0.0;
        }
        climb.started.get_or_insert(now);
        climb.stepped = now;
        let to = self.target_bps * climb.rule.factor.powf(elapsed.as_secs_f64());
        to.min(self.ceiling_bps * climb.rule.up_to) - self.target_bps
    }

    /// Whether the next probe is a lenient one ([`Tuning::lenient_probe_after`]).
    fn lenient(&self, now: Duration) -> bool {
        self.tuning
            .lenient_probe_after
            .is_some_and(|after| now.saturating_sub(self.undisturbed_since) >= after)
    }

    /// What to go back to if the RTT behind this decrease turns out to be a lone peak; or, if one
    /// was undone under [`Tuning::undo_apart`] ago, how long ago (this decrease stays).
    fn undoable(
        &self,
        viewer: u32,
        signal: Signal,
        now: Duration,
    ) -> (Option<Undoable>, Option<Duration>) {
        let peak = match signal {
            Signal::Rtt { now, .. } | Signal::RttStep { to: now, .. } => now,
            _ => return (None, None),
        };
        let lone = self
            .tuning
            .undo_rtt_under
            .zip(self.viewers.get(&viewer))
            .is_some_and(|(under, v)| v.lone_peak(under, &self.tuning));
        if !lone {
            return (None, None);
        }
        let since = self.last_undone.map(|at| now.saturating_sub(at));
        if let Some(since) = since.filter(|&since| since < self.tuning.undo_apart) {
            return (None, Some(since));
        }
        let before = Undoable {
            viewer,
            at: now,
            peak,
            target_bps: self.target_bps,
            capacity: self.capacity,
            last_decrease: self.last_decrease,
            undisturbed_since: self.undisturbed_since,
            quiet_at_cap_since: self.quiet_at_cap_since.filter(|_| self.lenient(now)),
        };
        (Some(before), None)
    }

    /// Undoes the last decrease if it may be and its viewer's next RTT came, low, with nothing
    /// lost nor NACKed: target and capacity as before it. Loss, another high RTT, 3 s without one, or
    /// any other viewer with a sign of trouble meanwhile ([`Viewer::calm`]): it stays, and what the
    /// others say goes its usual way.
    fn undo(&mut self, now: Duration) -> Option<Undone> {
        let (before, under) = self.undoable.zip(self.tuning.undo_rtt_under)?;
        let waiting = self.others_calm(before.viewer, under, now)
            && now.saturating_sub(before.at) <= RTT_VALID_FOR;
        let clean = self.viewers.get(&before.viewer).filter(|v| {
            waiting
                && v.window_report_loss() < self.tuning.nack_clean
                && v.nack_share() < self.tuning.nack_clean
        });
        let Some(v) = clean else {
            self.undoable = None;
            return None;
        };
        let &(_, over) = v.rises.back().filter(|&&(at, _)| at > before.at)?;
        let (next, baseline) = (v.last_rtt?, v.rtt_base.min()?);
        self.undoable = None;
        if over >= under {
            return None;
        }
        let undone = Undone {
            viewer: before.viewer,
            peak: before.peak,
            next,
            baseline,
            after: now.saturating_sub(before.at),
            from_bps: self.target_bps,
        };
        self.target_bps = before.target_bps;
        self.capacity = before.capacity;
        self.last_decrease = before.last_decrease;
        self.undisturbed_since = before.undisturbed_since;
        self.quiet_at_cap_since = before.quiet_at_cap_since;
        self.last_undone = Some(now);
        self.provisional = None;
        Some(undone)
    }

    /// Whether every viewer but `viewer` is [`Viewer::calm`].
    fn others_calm(&self, viewer: u32, under: Duration, now: Duration) -> bool {
        self.viewers
            .iter()
            .filter(|&(&id, v)| id != viewer && !v.ignored)
            .all(|(_, v)| v.calm(under, now, &self.tuning))
    }

    /// Discards the last decrease's capacity ([`Tuning::capacity_provisional`]) if its viewer's next
    /// RTT shows no queue: the decrease stays, the climb goes on as before it. A high one, 3 s without
    /// one, another viewer in trouble or a discard under [`Tuning::discard_apart`] before the
    /// decrease: the capacity stays.
    fn discard_capacity(&mut self, now: Duration) -> Option<Discarded> {
        let p = self.provisional?;
        let clean = self.tuning.rtt_rise_clean;
        let waiting = now.saturating_sub(p.at) <= RTT_VALID_FOR;
        let v = self.viewers.get(&p.viewer);
        let Some(v) = v.filter(|_| waiting && self.others_calm(p.viewer, clean, now)) else {
            self.provisional = None;
            return None;
        };
        let &(_, over) = v.rises.back().filter(|&&(at, _)| at > p.at)?;
        let (next, baseline) = (v.last_rtt?, v.rtt_base.min()?);
        self.provisional = None;
        if over >= clean {
            return None;
        }
        self.capacity = p.before;
        self.last_discarded = Some(now);
        Some(Discarded {
            viewer: p.viewer,
            next,
            baseline,
            cap_bps: p.before.map(|(estimate, _)| self.capacity_cap(estimate)),
        })
    }

    /// Whether the stream sends far less than the target allows ([`Tuning::capacity_needs_filling`]).
    fn far_from_filling(&self, now: Duration) -> bool {
        let tuning = &self.tuning;
        tuning.capacity_needs_filling
            && self
                .peak_sent(now, tuning.decrease_peak_window, true)
                .is_some_and(|peak| peak < self.target_bps * tuning.app_limited_share)
    }

    /// A decrease for `viewer`'s `signal`: if a delay (RTT, jitter), its report has been acted
    /// on.
    fn spend_delay(&mut self, viewer: u32, signal: Signal) {
        if matches!(
            signal,
            Signal::Rtt { .. } | Signal::RttStep { .. } | Signal::Jitter { .. }
        ) && let Some(v) = self.viewers.get_mut(&viewer)
        {
            v.delay_spent = true;
        }
    }

    /// The target that sends `capacity_share` of `estimate` (the pacer sends up to
    /// `sending_factor` times the target), never under the floor.
    fn capacity_cap(&self, estimate: f64) -> f64 {
        (estimate * self.tuning.capacity_share / self.tuning.sending_factor).max(self.floor_bps)
    }

    /// After a decrease for `viewer`'s congestion at `now`: what it got over the NACK window
    /// becomes the capacity estimate. A later decrease of the same congestion replaces it only
    /// if its window lost packets (the link overflowed: what got through is the link); without
    /// loss it measures a stream already slowed down, under the link.
    fn remember_capacity(&mut self, viewer: u32, now: Duration) -> Option<CapacityEstimate> {
        if !self.tuning.capacity_memory || self.far_from_filling(now) {
            return None;
        }
        let v = self.viewers.get(&viewer)?;
        // Item 44: loss without a queue (bursts on a link with room) says nothing of the
        // link's capacity: the decrease applies, nothing is recorded, the climb recovers
        if self.tuning.capacity_needs_queue && !v.queue_evidence(&self.tuning) {
            return None;
        }
        let (delivered, sent_bps, lost) = v.delivered()?;
        let estimate = match self.capacity {
            Some((previous, at))
                if now.saturating_sub(at) <= self.tuning.capacity_episode
                    && lost < self.tuning.nack_clean =>
            {
                previous
            }
            _ => delivered,
        };
        self.capacity = Some((estimate, now));
        Some(CapacityEstimate {
            delivered_bps: estimate,
            sent_bps,
            lost,
            cap_bps: self.capacity_cap(estimate),
        })
    }

    /// Within the wait after a decrease: a report from `viewer` that came after the decrease
    /// and lost packets over its own interval (the link still overflowed; the NACK window would
    /// still hold the losses from before the decrease, and a stream that merely slowed down
    /// gets all through), whose capacity cap is 5% or more under the target (see the congested
    /// branch of [`Self::tick`]); it becomes the estimate.
    fn capacity_correction(&mut self, viewer: u32, now: Duration) -> Option<CapacityEstimate> {
        let since = self.last_decrease?;
        if !self.tuning.capacity_memory || self.far_from_filling(now) {
            return None;
        }
        let v = self.viewers.get(&viewer)?;
        if self.tuning.capacity_needs_queue && !v.queue_evidence(&self.tuning) {
            return None;
        }
        let (delivered, sent_bps, _) = v.delivered_since(Some(since))?;
        let lost = v.last_report_loss.unwrap_or(0.0);
        let cap_bps = self.capacity_cap(delivered);
        if lost < self.tuning.nack_clean || cap_bps > self.target_bps * 0.95 {
            return None;
        }
        self.capacity = Some((delivered, now));
        Some(CapacityEstimate {
            delivered_bps: delivered,
            sent_bps,
            lost,
            cap_bps,
        })
    }

    /// A failed probe that showed a queue measured the link: what `viewer` got over the latest
    /// reports becomes the estimate.
    fn measure_capacity(&mut self, viewer: u32, now: Duration) -> Option<CapacityEstimate> {
        if !self.tuning.capacity_memory {
            return None;
        }
        let (delivered, sent_bps, lost) = self.viewers.get(&viewer)?.delivered()?;
        self.capacity = Some((delivered, now));
        Some(CapacityEstimate {
            delivered_bps: delivered,
            sent_bps,
            lost,
            cap_bps: self.capacity_cap(delivered),
        })
    }

    /// What the reports since probe `p` started say: a report with the RTT over its baseline
    /// by more than `rtt_rise_clean`, NACKs at the congested share or a viewer gone silent
    /// fail it; the last `probe_reports` reports with an RTT of every viewer quiet (RTT within
    /// `rtt_quiet`, NACKs under the clean share), `probe_min` after the start, pass it; no
    /// verdict by `probe_timeout`, it gives up. A lenient probe ([`Tuning::lenient_probe_after`])
    /// takes a single peak: see [`Tuning::lenient_probe_fails`]; it passes with as many quiet RTTs
    /// in all, the latest one among them (a queue that grows brings none).
    fn probe_verdict(&self, p: Probe, now: Duration) -> ProbeVerdict {
        let tuning = &self.tuning;
        let mut ids: Vec<u32> = self
            .viewers
            .iter()
            .filter(|(_, v)| !v.ignored)
            .map(|(&id, _)| id)
            .collect();
        ids.sort_unstable();
        let mut pending = None;
        for &id in &ids {
            let v = &self.viewers[&id];
            let base = v.rtt_base.min();
            let since: Vec<(Option<Duration>, f64)> = v
                .reports
                .iter()
                .filter(|&&(at, _, _)| at > p.started)
                .map(|&(_, rtt, nacks)| (rtt, nacks))
                .collect();
            if p.lenient
                && let Some(signal) = v.probe_queue(&since, tuning)
            {
                return ProbeVerdict::Failed {
                    viewer: id,
                    signal: Some(signal),
                    queue: true,
                };
            }
            for &(rtt, _) in &since {
                if !p.lenient
                    && let (Some(rtt), Some(base)) = (rtt, base)
                    && rtt > base + tuning.rtt_quiet
                {
                    // Over the clean rise: a queue, measured. Between the quiet and the clean
                    // rise the probe can no longer pass, and holding it on only fills the queue:
                    // it ends, with nothing recorded
                    return ProbeVerdict::Failed {
                        viewer: id,
                        signal: Some(Signal::Rtt {
                            now: rtt,
                            baseline: base,
                        }),
                        queue: rtt > base + tuning.rtt_rise_clean,
                    };
                }
            }
            let nacks = v.nacks(tuning);
            if nacks >= tuning.nack_congested {
                return ProbeVerdict::Failed {
                    viewer: id,
                    signal: Some(Signal::Nacks(nacks)),
                    queue: v.queue_evidence(tuning),
                };
            }
            let silent = now.saturating_sub(v.last_feedback);
            if silent > tuning.silent_uncertain {
                return ProbeVerdict::Failed {
                    viewer: id,
                    signal: Some(Signal::Silent(silent)),
                    queue: false,
                };
            }
            let with_rtt: Vec<(Duration, f64)> = since
                .iter()
                .filter_map(|&(rtt, nacks)| rtt.map(|r| (r, nacks)))
                .collect();
            let is_quiet = |&(rtt, _): &(Duration, f64)| {
                base.is_some_and(|base| rtt <= base + tuning.rtt_quiet)
            };
            let passed = if p.lenient {
                with_rtt.iter().filter(|r| is_quiet(r)).count() >= tuning.probe_reports
                    && with_rtt.last().is_some_and(is_quiet)
                    && nacks < tuning.nack_clean
            } else {
                with_rtt.len() >= tuning.probe_reports
                    && base.is_some_and(|base| {
                        with_rtt
                            .iter()
                            .rev()
                            .take(tuning.probe_reports)
                            .all(|&(rtt, nacks)| {
                                rtt <= base + tuning.rtt_quiet && nacks < tuning.nack_clean
                            })
                    })
            };
            if !passed {
                pending = pending.or(Some(id));
            }
        }
        let elapsed = now.saturating_sub(p.started);
        match pending {
            None if !ids.is_empty() && elapsed >= tuning.probe_min => ProbeVerdict::Passed {
                delivered: ids
                    .iter()
                    .filter_map(|id| self.viewers[id].delivered().map(|(d, _, _)| d))
                    .reduce(f64::min)
                    .unwrap_or(p.to),
            },
            _ if elapsed >= tuning.probe_timeout => ProbeVerdict::Failed {
                viewer: pending.or(ids.first().copied()).unwrap_or(0),
                signal: None,
                queue: false,
            },
            _ => ProbeVerdict::Continue,
        }
    }

    /// Whether keyframes may pass at the pacer's boost: with `boost_needs_clean_rtt`, only
    /// while every viewer in the calculation has a clean RTT (within 50 ms of its baseline: the
    /// queue is not growing); an IDR at the boost into a growing queue overflows it.
    pub fn keyframe_boost(&self) -> bool {
        // An IDR at the boost during a probe would land on the queue the probe may be growing
        if self.probe.is_some() {
            return false;
        }
        !self.tuning.boost_needs_clean_rtt
            || self
                .viewers
                .values()
                .filter(|v| !v.ignored)
                .all(|v| v.rtt_is_clean(&self.tuning))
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
    /// report's RTT, jitter and loss, the packets received since the report before and over
    /// how long; how many reports, whether the RTT is an earlier one's than the last and how old,
    /// the loss by the browser's own count in each of the last two report intervals) with what
    /// the controller makes of it (the NACKed share over its window, the
    /// RTT and jitter baselines), and when in the session resends were refused as too old and
    /// reports lost 5% or more ([`Marks`](crate::proactive_idr::Marks)). `key=value` fields,
    /// viewers apart by ` | `, `-` for no value: the replay reads it back into samples.
    pub fn signals_line(
        &self,
        queue_wait: Duration,
        samples: &[(u32, Sample, crate::proactive_idr::Marks)],
    ) -> String {
        let ms = |d: Option<Duration>| {
            d.map_or("-".to_owned(), |d| {
                format!("{:.1}", d.as_secs_f64() * 1000.0)
            })
        };
        let own_losses = |s: &Sample| {
            let each = s.interval_losses.into_iter().flatten();
            let each: Vec<String> = each.map(|l| format!("{:.2}", l * 100.0)).collect();
            if each.is_empty() {
                "-".to_owned()
            } else {
                each.join("/")
            }
        };
        let mut line = format!("rate: signals: wait_ms={}", ms(Some(queue_wait)));
        for (id, s, marks) in samples {
            let viewer = self.viewers.get(id);
            let report = |v: Option<Duration>| ms(v.filter(|_| s.new_report));
            line += &format!(
                " | v={id} sent={} bytes={} kf={} kf_bytes={} asked={} nack_pct={} report={} \
                 rtt_ms={} rtt_base_ms={} jitter_ms={} jitter_base_ms={} loss_pct={} rcv={} \
                 rcv_ms={} exp={} rrs={} rtt_earlier_rr={} rtt_age_ms={} rtt_low_ms={} own_loss_pct={} {marks}",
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
                s.received.map_or("-".to_owned(), |(n, _)| n.to_string()),
                ms(s.received.map(|(_, d)| d)),
                s.expected.map_or("-".to_owned(), |n| n.to_string()),
                s.reports,
                s.rtt
                    .filter(|_| s.new_report)
                    .map_or("-".to_owned(), |_| u8::from(s.rtt_from_earlier).to_string()),
                report(s.rtt.map(|_| s.rtt_age)),
                report(s.rtt_lowest),
                own_losses(s),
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
                    .min(f64::from(FREEZE_EXPIRY_BPS))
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
///
/// The interval is kept on the clock, not on the ticks: a change the interval holds back goes
/// out at [`Self::due_at`], where the serve loop wakes for it ([`Self::retry`]), not at the
/// next tick. The ticks are 1 s apart only on average: in C (netem, 2026-12-15) every climb
/// step came 2 s after the last, because the tick after each change came 0.999 s after it.
#[derive(Debug, Clone)]
pub struct RateApplier {
    applied_bps: u32,
    last_change: Option<Duration>,
    reason: String,
    /// The latest decision's target, and whether it was at the floor or the ceiling
    wanted: Option<(u32, bool)>,
}

impl RateApplier {
    pub const MIN_INTERVAL: Duration = Duration::from_secs(1);
    pub const MIN_CHANGE: f64 = 0.05;

    /// The rate applied last (the encoder's).
    pub fn applied_bps(&self) -> u32 {
        self.applied_bps
    }

    /// `applied_bps`: the rate the encoder was opened with.
    pub fn new(applied_bps: u32) -> Self {
        Self {
            applied_bps,
            last_change: None,
            reason: "start".to_owned(),
            wanted: None,
        }
    }

    /// The change to make after `decision` at `now`, if any.
    pub fn update(&mut self, now: Duration, decision: &Decision) -> Option<RateChange> {
        match decision.action {
            Action::Decrease { viewer, signal } => {
                self.reason = format!("viewer {viewer}: {signal}")
            }
            Action::Undone(u) => {
                self.reason = format!(
                    "the last decrease undone: viewer {}: {}",
                    u.viewer,
                    Signal::Rtt {
                        now: u.next,
                        baseline: u.baseline
                    }
                )
            }
            Action::Increase => self.reason = "the links are clean".to_owned(),
            Action::Probe => self.reason = "probe past the capacity cap".to_owned(),
            Action::ProbeEnded => {
                self.reason = match decision.probe {
                    Some(ProbeEvent::Failed {
                        viewer,
                        signal: Some(signal),
                        ..
                    }) => format!("probe failed: viewer {viewer}: {signal}"),
                    _ => "probe gave up: no verdict in time".to_owned(),
                }
            }
            Action::Waiting | Action::Uncertain { .. } | Action::Frozen | Action::Hold => {}
        }
        if decision.freeze == Some(FreezeEvent::Expired) {
            self.reason = "application-limited for 60 s: back to at most 2 Mbit/s".to_owned();
        }
        self.wanted = Some((decision.target_bps, decision.at_limit));
        self.retry(now)
    }

    /// When the change the latest decision wants may go, if [`Self::MIN_INTERVAL`] holds it
    /// back: the serve loop wakes then and calls [`Self::retry`].
    pub fn due_at(&self) -> Option<Duration> {
        self.wanted_change()
            .and(self.last_change)
            .map(|last| last + Self::MIN_INTERVAL)
    }

    /// The change the latest decision wants, if [`Self::MIN_INTERVAL`] since the last one has
    /// passed at `now` (the same decision again: nothing new to decide between ticks).
    pub fn retry(&mut self, now: Duration) -> Option<RateChange> {
        let target = self.wanted_change()?;
        let time = self
            .last_change
            .is_none_or(|last| now.saturating_sub(last) >= Self::MIN_INTERVAL);
        if !time {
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

    /// The latest decision's target, if far enough from the rate applied to change it.
    fn wanted_change(&self) -> Option<u32> {
        let (target, at_limit) = self.wanted?;
        let applied = f64::from(self.applied_bps);
        // A target at the ceiling or the floor goes out however close: it moves no further
        let far_enough = (f64::from(target) - applied).abs() >= applied * Self::MIN_CHANGE
            || (at_limit && target != self.applied_bps);
        far_enough.then_some(target)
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
            ..Sample::default()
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

    /// The default tuning without the capacity memory (item 40 a) and with the 5%/s climb from
    /// the start: for the tests of everything else, whose numbers it would only move.
    fn plain() -> Tuning {
        Tuning {
            capacity_memory: false,
            first_increase_per_second: 0.05,
            ..Tuning::before_fast_start()
        }
    }

    /// [`plain`], at `bps`.
    fn plain_at(bps: u32) -> RateController {
        let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, plain());
        c.target_bps = f64::from(bps);
        c
    }

    #[test]
    fn test_starts_at_the_floor() {
        assert_eq!(controller().target_bps(), FLOOR_1080P30_BPS);
        let low = RateController::new(FLOOR_1080P30_BPS, 1_800_000, Tuning::default());
        assert_eq!(low.target_bps(), FLOOR_1080P30_BPS);
        // A ceiling under the floor: the floor wins
        let under = RateController::new(FLOOR_1080P30_BPS, 1_000_000, Tuning::default());
        assert_eq!(under.target_bps(), FLOOR_1080P30_BPS);
    }

    #[test]
    fn test_no_climb_before_the_first_rtt() {
        let mut c = controller();
        // Reports, but none echoes a sender report yet: no RTT
        let blind = Sample {
            rtt: None,
            ..at_rate(1_500_000)
        };
        let d = run(&mut c, 0, [blind, blind, blind]);
        for d in &d {
            assert_eq!(d.hold, Some(HoldReason::NoRtt { viewer: 1 }), "{d:?}");
            assert_eq!(d.target_bps, FLOOR_1080P30_BPS);
        }
        // The first RTT, clean: it climbs
        let d = run(&mut c, 3, [at_rate(1_500_000)]);
        assert_eq!(d[0].action, Action::Increase);
    }

    /// The default rate, with the faster first climb or without.
    fn at_6m(fast: bool) -> RateController {
        let tuning = if fast {
            Tuning::default()
        } else {
            Tuning::before_fast_start()
        };
        RateController::new(FLOOR_1080P30_BPS, 6_000_000, tuning)
    }

    /// `seconds` of clean samples that fill 0.9 of the target, as a game does.
    fn fill(c: &mut RateController, start: u32, seconds: u32) -> Vec<Decision> {
        (start..start + seconds)
            .flat_map(|t| {
                let sent = u64::from(c.target_bps()) * 9 / 10;
                run(c, t, [at_rate(sent)])
            })
            .collect()
    }

    #[test]
    fn test_fast_start_multiplies_up_to_75_percent_then_climbs_as_before() {
        let targets = |fast| {
            let d = fill(&mut at_6m(fast), 0, 16);
            let kbps = |d: &Decision| d.target_bps / 1000;
            (d.iter().map(kbps).collect::<Vec<_>>(), d)
        };
        let (fast, decisions) = targets(true);
        // The first second measures no rate yet; then x1.25 a second (6% where that is more)
        assert_eq!(fast[..8], [1500, 1875, 2343, 2929, 3662, 4500, 4860, 5220]);
        assert_eq!(fast[10], 6000);
        let over: Vec<_> = decisions.iter().filter_map(|d| d.fast_start_over).collect();
        assert_eq!(over, [FastStartEnd::Reached]);
        let (before, decisions) = targets(false);
        assert_eq!(before[..4], [1500, 1860, 2220, 2580]);
        assert_eq!(before.iter().position(|&t| t == 6000), Some(13));
        assert!(decisions.iter().all(|d| d.fast_start_over.is_none()));
    }

    /// The first sign of trouble ends it for good, congested or not: from there on the target moves
    /// as that of a controller that never had it, put at the same rate.
    #[test]
    fn test_fast_start_is_over_at_the_first_sign_of_trouble() {
        let with_rtt = |ms: u32| Sample {
            rtt: Some(ms * MS),
            ..at_rate(1_800_000)
        };
        let lost = Sample {
            interval_losses: [Some(0.03), Some(0.03)],
            ..sample(12)
        };
        for (sign, congested) in [(with_rtt(135), false), (with_rtt(260), true), (lost, false)] {
            let mut c = at_6m(true);
            fill(&mut c, 0, 3);
            let at = c.target_bps();
            let d = run(&mut c, 3, [sign])[0];
            assert!(
                matches!(
                    d.fast_start_over,
                    Some(FastStartEnd::Signal { viewer: 1, .. })
                ),
                "{d:?}"
            );
            let decreased = matches!(d.action, Action::Decrease { .. });
            assert_eq!(decreased, congested, "{d:?}");
            assert!(if congested {
                d.target_bps < at
            } else {
                d.target_bps == at
            });
            let after = fill(&mut c, 4, 20);
            assert!(after.iter().all(|d| d.fast_start_over.is_none()));
            for pair in after.windows(2) {
                let step = pair[1].target_bps.saturating_sub(pair[0].target_bps);
                assert!(step <= 360_001, "{step}");
            }
        }
    }

    #[test]
    fn test_fast_start_waits_for_a_new_rtt() {
        let mut c = at_6m(true);
        fill(&mut c, 0, 3);
        let from = c.target_bps();
        // A report that echoes the same sender report: clean still, but nothing new seen
        let blind = Sample {
            rtt: None,
            ..at_rate(2_100_000)
        };
        let d = run(&mut c, 3, [blind])[0];
        assert_eq!(d.target_bps, from + 360_000, "as any other climb");
        let d = run(&mut c, 4, [at_rate(2_500_000)])[0];
        assert_eq!(
            d.target_bps,
            ((from + 360_000) as f64 * 1.25).round() as u32
        );
    }

    /// Light content: the climb cap (1.5 times what is sent) holds the target as before, and the
    /// movement that comes after the 15 s finds the usual climb.
    #[test]
    fn test_fast_start_keeps_the_climb_cap_and_ends_with_its_time() {
        let mut fast = at_6m(true);
        let mut before = at_6m(false);
        let light = || (0..25).map(|_| at_rate(1_300_000));
        let a = run(&mut fast, 0, light());
        let b = run(&mut before, 0, light());
        let sent = f64::from(at_rate(1_300_000).bytes_sent as u32) * 8.0;
        assert!(
            a.iter()
                .all(|d| f64::from(d.target_bps) <= sent * 1.5 + 1.0)
        );
        assert_eq!(a[24].target_bps, b[24].target_bps);
        let over: Vec<_> = (a.iter().enumerate())
            .filter_map(|(t, d)| d.fast_start_over.map(|why| (t, why)))
            .collect();
        assert_eq!(over, [(15, FastStartEnd::Time)]);
        let (a, b) = (fill(&mut fast, 25, 15), fill(&mut before, 25, 15));
        let targets = |d: &[Decision]| d.iter().map(|d| d.target_bps).collect::<Vec<_>>();
        assert_eq!(targets(&a), targets(&b));
    }

    /// Who comes and goes: a viewer who joins at 6 Mbit/s finds that rate and moves nobody's; once
    /// everyone left it stays, and so the first one back starts at it, whatever that link carries.
    #[test]
    fn test_the_rate_stays_for_who_joins_and_for_who_comes_back() {
        let mut c = at_6m(true);
        fill(&mut c, 0, 14);
        assert_eq!(c.target_bps(), 6_000_000);
        let both = |c: &mut RateController, t: u32, second: Sample| {
            for (viewer, s) in [(1, at_rate(5_400_000)), (2, second)] {
                c.observe(viewer, Sample { at: S * t, ..s });
            }
            c.tick(S * t)
        };
        // The second one: no report yet, then clean, then congested, which lowers everyone's
        let silent = Sample {
            new_report: false,
            rtt: None,
            ..at_rate(5_400_000)
        };
        assert_eq!(both(&mut c, 14, silent).target_bps, 6_000_000);
        assert_eq!(both(&mut c, 15, at_rate(5_400_000)).target_bps, 6_000_000);
        let queued = Sample {
            rtt: Some(400 * MS),
            ..at_rate(5_400_000)
        };
        let mut weak = c.clone();
        let d = both(&mut weak, 16, queued);
        assert!(matches!(d.action, Action::Decrease { viewer: 2, .. }));
        assert!(d.target_bps < 5_000_000);
        // Everyone leaves
        c.forget(1);
        c.forget(2);
        for t in 16..120 {
            let d = c.tick(S * t);
            assert_eq!(d.hold, Some(HoldReason::NoViewers));
            assert_eq!(d.target_bps, 6_000_000);
        }
        assert_eq!(run(&mut c, 120, [silent])[0].target_bps, 6_000_000);
        // ...and after a congestion: the lower rate stays too, and the fast start does not come back
        weak.forget(1);
        weak.forget(2);
        let low = weak.target_bps();
        assert_eq!(weak.tick(60 * S).target_bps, low);
        let back = fill(&mut weak, 61, 6);
        assert!(
            back.windows(2)
                .all(|w| w[1].target_bps <= w[0].target_bps + 360_001)
        );
    }

    /// Whether each second of `samples` raised the target, after 2 s at a 100 ms RTT.
    fn raises(tuning: Tuning, samples: &[Sample]) -> Vec<bool> {
        let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, tuning);
        run(&mut c, 0, [sample(0); 2]);
        let decisions = run(&mut c, 2, samples.iter().copied());
        decisions
            .iter()
            .map(|d| d.action == Action::Increase)
            .collect()
    }

    /// A clean second whose report brings this RTT, or none.
    fn report(rtt_ms: Option<u64>) -> Sample {
        Sample {
            rtt: rtt_ms.map(|ms| ms as u32 * MS),
            ..sample(0)
        }
    }

    #[test]
    fn test_an_rtt_30_ms_over_holds_the_climb_through_reports_without_one() {
        // E2 seed 1 in the rate simulator: 47 ms over, then a sample without an RTT
        let seen = [Some(147), None, None, Some(105), None].map(report);
        assert_eq!(
            raises(Tuning::default(), &seen),
            [false, false, false, true, true]
        );
        assert_eq!(raises(Tuning::item_52(), &seen), [true; 5], "item 52");
        let edge = [Some(129), Some(130)].map(report);
        assert_eq!(raises(Tuning::default(), &edge), [true, false]);
        // A second without any report says nothing either
        let quiet = Sample {
            new_report: false,
            packets_asked: 1,
            ..report(None)
        };
        let seen = [report(Some(147)), quiet, report(Some(100))];
        assert_eq!(raises(Tuning::default(), &seen), [false, false, true]);
    }

    #[test]
    fn test_an_unclean_rtt_is_forgotten_after_3_s_without_another() {
        for over in [140, 190] {
            let seen = [Some(over), None, None, None, None, None].map(report);
            assert_eq!(
                raises(Tuning::default(), &seen),
                [false, false, false, false, true, true],
                "{over} ms"
            );
        }
        // Each one starts the 3 s again
        let seen = [Some(140), None, None, Some(140), None, None, None, None].map(report);
        let last = raises(Tuning::default(), &seen);
        assert_eq!(last.iter().position(|&r| r), Some(7), "{last:?}");
    }

    #[test]
    fn test_the_3_s_count_from_when_the_rtt_came() {
        // It came 900 ms before its sample: at 2.9 s old it holds, at 3.9 not (3 s from the
        // sample would hold once more)
        let unclean = Sample {
            rtt_age: 900 * MS,
            rtt_from_earlier: true,
            ..report(Some(140))
        };
        let seen = [unclean, report(None), report(None), report(None)];
        assert_eq!(
            raises(Tuning::default(), &seen),
            [false, false, false, true]
        );
    }

    #[test]
    fn test_what_got_through_between_two_reports() {
        let report = |at: Duration, highest: u32, total_lost: i64| ReportPoint {
            at,
            rtt: None,
            jitter: Duration::ZERO,
            fraction_lost: 0.0,
            highest,
            total_lost,
        };
        let a = report(S, 1_000, 10);
        let b = report(2 * S, 1_300, 25);
        // 300 further, 15 more lost: 285 in 1 s
        assert_eq!(b.since(&a), Some((300, 285, S)));
        // Resends that arrived lower the count of the lost: they took the link too
        assert_eq!(report(3 * S, 1_400, 20).since(&b), Some((100, 105, S)));
        // Across the wrap of the extended number; not backwards in time
        let wrap = report(S, u32::MAX - 5, 0);
        let past = report(1_500 * MS, 100, 0);
        assert_eq!(past.since(&wrap), Some((106, 106, 500 * MS)));
        assert_eq!(a.since(&b), None);
    }

    #[test]
    fn test_two_lossy_reports_in_one_sample_corroborate_the_nacks() {
        // 30 of 250 packets asked for; each of the two reports' intervals lost 10%
        let two = Sample {
            packets_asked: 30,
            received: Some((225, S)),
            expected: Some(250),
            report_loss: Some(0.0),
            ..sample(0)
        };
        let congested = |losses: [Option<f64>; 2]| {
            let mut c = plain_at(3_000_000);
            run(&mut c, 0, [sample(0); 2]);
            let s = Sample {
                interval_losses: losses,
                ..two
            };
            let d = run(&mut c, 2, [s])[0];
            matches!(d.action, Action::Decrease { .. })
        };
        assert!(congested([Some(0.1), Some(0.1)]));
        assert!(!congested([None, Some(0.1)]), "one interval alone");
        assert!(
            !congested([None; 2]),
            "from an older log: the sample as one"
        );
        assert!(!congested([Some(0.2), Some(0.0)]), "found by the next");
    }

    #[test]
    fn test_an_unclean_rtt_kept_lowers_nothing_by_itself() {
        // The report that shows a congestion costs one decrease; the ones after it, without an
        // RTT, none (the hold after the decrease is 2 s)
        let mut c = plain_at(3_000_000);
        run(&mut c, 0, [sample(0); 2]);
        let seen = [Some(250), None, None, None].map(report);
        let decisions = run(&mut c, 2, seen);
        let lowered = |d: &Decision| matches!(d.action, Action::Decrease { .. });
        assert!(lowered(&decisions[0]), "{decisions:?}");
        assert!(!decisions[1..].iter().any(lowered), "{decisions:?}");
        assert!(
            decisions[1..].iter().all(|d| d.action == Action::Hold),
            "{decisions:?}"
        );
    }

    #[test]
    fn test_the_rtt_baseline_is_the_lowest_report_of_the_last_30_s() {
        let mut c = controller();
        // E2, 2026-12-15: the first RTT already came through a queue, 346 ms
        let mut queued = at_rate(1_500_000);
        queued.rtt = Some(346 * MS);
        let blind = Sample {
            rtt: None,
            ..at_rate(1_500_000)
        };
        run(&mut c, 0, [queued, blind, at_rate(1_500_000)]);
        // The next report at 100 ms is the baseline at once; one without an RTT says nothing
        let base = |c: &RateController| c.viewers[&1].rtt_base.min();
        assert_eq!(base(&c), Some(100 * MS));
        // Higher RTTs enter the window but not the minimum, until the lower one is 30 s old
        let mut high = at_rate(1_500_000);
        high.rtt = Some(180 * MS);
        run(&mut c, 3, (0..30).map(|_| high));
        assert_eq!(base(&c), Some(100 * MS));
        run(&mut c, 33, [high]);
        assert_eq!(base(&c), Some(180 * MS));
    }

    /// Two reports in one tick, the first at 100 ms and the second through a queue at 210: the
    /// baseline takes the first and the second is the RTT now, so the target falls instead of
    /// climbing on 210 ms as the baseline. The same with the reports the other way round leaves the
    /// newest, 100 ms, clean.
    #[test]
    fn test_the_baseline_takes_the_lowest_rtt_of_a_tick_and_the_newest_is_the_rtt_now() {
        let report = |ms: u32, rtt: u32| ReportPoint {
            at: ms * MS,
            rtt: Some(rtt * MS),
            jitter: 5 * MS,
            fraction_lost: 0.0,
            highest: ms,
            total_lost: 0,
        };
        let tick = |tuning: Tuning, rtts: [u32; 2]| {
            let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, tuning);
            c.target_bps = 3_000_000.0;
            // Sending at the target, no RTT yet
            let blind = Sample {
                rtt: None,
                ..at_rate(3_000_000)
            };
            run(&mut c, 0, [blind; 5]);
            let sample = Sample {
                at: 5 * S,
                ..at_rate(3_000_000)
            }
            .with_reports(None, &[report(4_300, rtts[0]), report(4_900, rtts[1])], 2);
            assert_eq!(sample.rtt, Some(rtts[1] * MS), "the newest");
            c.observe(1, sample);
            let action = c.tick(5 * S).action;
            let falls = matches!(action, Action::Decrease { .. });
            assert!(falls || action == Action::Increase, "{rtts:?}: {action:?}");
            (c.viewers[&1].rtt_base.min().unwrap(), falls)
        };
        let as_before = Tuning::before_lowest_rtt();
        assert_eq!(tick(as_before, [100, 210]), (210 * MS, false));
        let now = Tuning::default();
        assert_eq!(tick(now, [100, 210]), (100 * MS, true));
        assert_eq!(tick(now, [210, 100]), (100 * MS, false));
    }

    /// The next RTT still showed the queue behind the last decrease: its capacity stays.
    fn queue_confirmed(c: &mut RateController) {
        assert!(c.provisional.take().is_some());
    }

    /// A controller at 8 Mbit/s with an 8 Mbit/s ceiling (room above the 1.5 floor for the
    /// capacity numbers), after 5 s of 6 Mbit/s that all got through.
    fn eight_mbit_after_a_clean_6() -> RateController {
        eight_mbit_after_a_clean_6_with(Tuning::default())
    }

    fn eight_mbit_after_a_clean_6_with(tuning: Tuning) -> RateController {
        let mut c = RateController::new(FLOOR_1080P30_BPS, 8_000_000, tuning);
        c.target_bps = 8_000_000.0;
        let clean = Sample {
            received: Some((625, S)),
            ..at_rate(6_000_000)
        };
        run(&mut c, 0, (0..5).map(|_| clean));
        c
    }

    /// 6 Mbit/s sent (625 packets of 1 200 bytes), `asked` of them NACKed, `received` got
    /// through in the second between the reports, the RTT 60 ms over its 100 ms baseline (a
    /// queue: what got through measures the link).
    fn at_6_mbit(asked: u64, received: u64) -> Sample {
        Sample {
            packets_asked: asked,
            received: Some((received, S)),
            report_loss: Some(asked as f64 / 625.0),
            rtt: Some(160 * MS),
            ..at_rate(6_000_000)
        }
    }

    #[test]
    fn test_a_decrease_goes_to_what_sends_0_9_of_what_got_through_and_caps_the_climb() {
        // Item 40's cap, aging out after 60 s (no probes)
        let mut c = eight_mbit_after_a_clean_6_with(Tuning::item_42());
        // 10% NACKed, 500 packets got through: 4.8 Mbit/s delivered. The target that sends 0.9
        // of it through the pacer's 1.3 x is 3.32 Mbit/s, under 0.85 x the 6 sent (5.1)
        let d = run(&mut c, 5, [at_6_mbit(63, 500)]);
        assert!(matches!(d[0].action, Action::Decrease { .. }));
        let estimate = d[0].capacity.expect("measured");
        assert!((estimate.delivered_bps - 4_800_000.0).abs() < 1.0);
        let cap: f64 = 4_800_000.0 * 0.9 / 1.3;
        assert!((estimate.cap_bps - cap).abs() < 1.0);
        assert_eq!(d[0].target_bps, cap.round() as u32);
        // Clean again, sending what the target allows: the climb stops at the cap, and says so
        let fits = Sample {
            received: Some((450, S)),
            ..at_rate(4_300_000)
        };
        let d = run(&mut c, 6, (0..58).map(|_| fits));
        assert!(
            d[2..58].iter().all(|d| d.target_bps == cap.round() as u32),
            "{d:?}"
        );
        assert!(
            matches!(d[10].hold, Some(HoldReason::Capacity { .. })),
            "{:?}",
            d[10]
        );
        // 60 s after the measure: it may climb past it, at 1% of the ceiling a second
        let d = run(&mut c, 64, (0..3).map(|_| fits));
        assert_eq!(d[1].action, Action::Increase);
        assert_eq!(d[2].target_bps - d[1].target_bps, 80_000);
    }

    #[test]
    fn test_a_later_decrease_of_the_same_congestion_keeps_the_estimate_unless_it_lost() {
        let mut c = eight_mbit_after_a_clean_6();
        let d = run(&mut c, 5, [at_6_mbit(63, 500)]);
        let first = d[0].capacity.expect("measured").delivered_bps;
        // 2 s later, still congested by the RTT, no loss, the stream slowed down: what got
        // through says less about the link than the first measure
        let mut slow = Sample {
            received: Some((300, S)),
            ..at_rate(3_000_000)
        };
        slow.rtt = Some(250 * MS);
        let d = run(&mut c, 6, [slow, slow]);
        assert!(matches!(d[1].action, Action::Decrease { .. }), "{d:?}");
        assert_eq!(d[1].capacity.expect("kept").delivered_bps, first);
    }

    #[test]
    fn test_within_the_wait_a_lossy_report_after_the_decrease_corrects_it() {
        let mut c = eight_mbit_after_a_clean_6();
        // The first measure straddled a drop of the link: 600 packets, 5.76 Mbit/s
        let d = run(&mut c, 5, [at_6_mbit(63, 600)]);
        let first = d[0].target_bps;
        // 1 s later (inside the 2 s wait) a report after the decrease: 300 got through, still
        // losing; the target goes to what sends 0.9 of 2.88 Mbit/s at once
        let d = run(&mut c, 6, [at_6_mbit(63, 300)]);
        assert!(matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
        let cap: f64 = 2_880_000.0 * 0.9 / 1.3;
        assert_eq!(d[0].target_bps, cap.round() as u32);
        assert!(d[0].target_bps < first);
        // Without loss, no correction: the wait holds
        let mut c = eight_mbit_after_a_clean_6();
        run(&mut c, 5, [at_6_mbit(63, 600)]);
        let d = run(&mut c, 6, [at_6_mbit(0, 300)]);
        assert_ne!(d[0].target_bps, cap.round() as u32);
    }

    #[test]
    fn test_loss_without_a_queue_lowers_the_rate_but_records_no_capacity() {
        // J: bursts of loss on a link with room, the RTT at its baseline
        let mut c = eight_mbit_after_a_clean_6();
        let burst = Sample {
            rtt: Some(100 * MS),
            ..at_6_mbit(63, 560)
        };
        let d = run(&mut c, 5, [burst]);
        assert!(matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
        assert_eq!(d[0].capacity, None);
        assert_eq!(d[0].target_bps, 5_100_000);
        // Clean again: the climb goes on past where a recorded capacity would have stopped it
        let fits = Sample {
            received: Some((530, S)),
            ..at_rate(5_100_000)
        };
        let d = run(&mut c, 6, (0..6).map(|_| fits));
        assert!(
            d.iter()
                .all(|d| !matches!(d.hold, Some(HoldReason::Capacity { .. })))
        );
        assert!(d[5].target_bps > 5_100_000, "{d:?}");
    }

    #[test]
    fn test_nacks_record_the_capacity_with_the_report_losing_and_the_rtt_30_ms_over() {
        for (rtt, recorded) in [(135, true), (125, false), (155, true)] {
            let mut c = eight_mbit_after_a_clean_6();
            let s = Sample {
                rtt: Some(rtt * MS),
                ..at_6_mbit(63, 500)
            };
            let d = run(&mut c, 5, [s]);
            assert!(
                matches!(d[0].action, Action::Decrease { .. }),
                "{rtt}: {d:?}"
            );
            assert_eq!(d[0].capacity.is_some(), recorded, "{rtt}: {d:?}");
        }
    }

    /// Capped at 3.32 Mbit/s (0.9 of 4.8 delivered, through the pacer) at t=5, then quiet at
    /// the cap: 450 packets a second got through, RTT at its 100 ms baseline, no NACK. The
    /// decisions from t=6 until the first probe starts, and the cap.
    fn capped_until_a_probe() -> (RateController, Vec<Decision>, f64) {
        let mut c = eight_mbit_after_a_clean_6();
        run(&mut c, 5, [at_6_mbit(63, 500)]);
        queue_confirmed(&mut c);
        let cap = c.target_bps;
        let mut d = Vec::new();
        for t in 6..60 {
            let decision = run(&mut c, t, [quiet_at_cap()])[0];
            d.push(decision);
            if decision.action == Action::Probe {
                return (c, d, cap);
            }
        }
        panic!("no probe: {d:?}");
    }

    /// A second of the phone on Wi-Fi: 2.8 Mbit/s, all of it got through, this RTT (4 ms at rest).
    fn on_wifi(rtt_ms: u64) -> Sample {
        Sample {
            received: Some((290, S)),
            expected: Some(290),
            rtt: Some(Duration::from_millis(rtt_ms)),
            ..at_rate(2_800_000)
        }
    }

    /// At 3 Mbit/s with a 4 ms RTT until t=2.
    fn three_mbit_on_wifi(tuning: Tuning) -> RateController {
        let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, tuning);
        c.target_bps = 3_000_000.0;
        // (a decrease long ago: the climb is the ordinary one)
        run(&mut c, 0, [on_wifi(4); 3]);
        c.target_bps = 3_000_000.0;
        c
    }

    #[test]
    fn test_a_lone_rtt_peak_lowers_the_rate_and_the_next_rtt_undoes_it() {
        // The session of 2026-12-23 at 107 s: 164.5 ms, 4.3 at rest, nothing lost, then 25 ms
        let mut c = three_mbit_on_wifi(Tuning::default());
        let d = run(&mut c, 3, [on_wifi(165), on_wifi(25)]);
        assert!(matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
        assert!(
            d[0].target_bps < 2_000_000 && d[0].capacity.is_some(),
            "{d:?}"
        );
        let Action::Undone(u) = d[1].action else {
            panic!("{:?}", d[1]);
        };
        assert_eq!((u.viewer, u.after), (1, S));
        assert_eq!((u.peak, u.next, u.baseline), (165 * MS, 25 * MS, 4 * MS));
        assert_eq!(d[1].target_bps, 3_000_000);
        assert_eq!(c.capacity, None, "nor a capacity");
        // And it climbs on at once: the 2 s after a decrease are not kept either
        assert_eq!(run(&mut c, 5, [on_wifi(4)])[0].action, Action::Increase);
        // Before: the decrease and its cap stayed
        let mut c = three_mbit_on_wifi(Tuning::before_wifi());
        let d = run(&mut c, 3, [on_wifi(165), on_wifi(25)]);
        assert_eq!(d[1].target_bps, d[0].target_bps);
        assert!(c.capacity.is_some());
    }

    /// Two viewers on Wi-Fi at 3 Mbit/s: a second for each pair of samples from t=3 on.
    fn two_on_wifi(pairs: &[(Sample, Sample)]) -> (RateController, Vec<Decision>) {
        let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, Tuning::default());
        let second = |c: &mut RateController, t: u32, pair: &(Sample, Sample)| {
            for (viewer, mut s) in [(1, pair.0), (2, pair.1)] {
                s.at = S * t;
                c.observe(viewer, s);
            }
            c.tick(S * t)
        };
        for t in 0..3 {
            second(&mut c, t, &(on_wifi(4), on_wifi(4)));
        }
        c.target_bps = 3_000_000.0;
        let d = pairs.iter().zip(3..).map(|(p, t)| second(&mut c, t, p));
        let d = d.collect();
        (c, d)
    }

    #[test]
    fn test_a_decrease_stays_while_another_viewer_is_in_trouble() {
        let lossy = Sample {
            report_loss: Some(0.03),
            ..on_wifi(4)
        };
        let nacked = Sample {
            packets_asked: 20,
            ..on_wifi(4)
        };
        for (why, at_cut, after) in [
            (
                "both rose, only the first is back",
                on_wifi(165),
                on_wifi(165),
            ),
            ("the second congested after it", on_wifi(4), on_wifi(165)),
            (
                "the second 60 ms over, under the signal",
                on_wifi(4),
                on_wifi(64),
            ),
            ("the second loses packets", on_wifi(4), lossy),
            ("the second asks for packets again", on_wifi(4), nacked),
        ] {
            let pairs = [
                (on_wifi(165), at_cut),
                (on_wifi(5), after),
                (on_wifi(5), on_wifi(4)),
            ];
            let (_, d) = two_on_wifi(&pairs);
            assert!(
                matches!(d[0].action, Action::Decrease { .. }),
                "{why}: {d:?}"
            );
            assert!(
                d.iter().all(|d| !matches!(d.action, Action::Undone(_))),
                "{why}: {d:?}"
            );
            assert!(d[2].target_bps <= d[0].target_bps, "{why}: {d:?}");
        }
        // The second's own signal lowers the rate once the wait is over
        let pairs = [
            (on_wifi(165), on_wifi(4)),
            (on_wifi(5), on_wifi(4)),
            (on_wifi(5), on_wifi(165)),
        ];
        let (_, d) = two_on_wifi(&pairs);
        assert!(matches!(d[1].action, Action::Undone(_)), "{d:?}");
        assert!(
            matches!(d[2].action, Action::Decrease { viewer: 2, .. }),
            "{d:?}"
        );
    }

    #[test]
    fn test_a_decrease_is_undone_with_the_other_viewer_calm() {
        let (c, d) = two_on_wifi(&[(on_wifi(165), on_wifi(4)), (on_wifi(5), on_wifi(20))]);
        assert!(
            matches!(d[1].action, Action::Undone(Undone { viewer: 1, .. })),
            "{d:?}"
        );
        assert_eq!((d[1].target_bps, c.capacity), (3_000_000, None));
        // A viewer left out for its silence does not count
        let mut c = three_mbit_on_wifi(Tuning::default());
        let mut gone = on_wifi(4);
        gone.at = 2 * S;
        c.observe(2, gone);
        c.viewers.get_mut(&2).unwrap().ignored = true;
        c.viewers.get_mut(&2).unwrap().last_report_loss = Some(0.5);
        c.viewers
            .get_mut(&2)
            .unwrap()
            .rises
            .push_back((2 * S, 200 * MS));
        let d = run(&mut c, 3, [on_wifi(165), on_wifi(5)]);
        assert!(matches!(d[1].action, Action::Undone(_)), "{d:?}");
    }

    /// A second of a burst: 36 of 290 packets lost and NACKed, the RTT at `rtt_ms`.
    fn burst_on_wifi(rtt_ms: u64) -> Sample {
        Sample {
            packets_asked: 36,
            report_loss: Some(0.14),
            ..on_wifi(rtt_ms)
        }
    }

    #[test]
    fn test_a_capacity_with_no_queue_at_the_next_rtt_is_discarded() {
        // The session of 2026-12-24 at 103 s: a burst while the RTTs were at 72, 55, 60 and 104 ms
        let after = |tuning: Tuning, next: &[u64]| {
            let mut c = three_mbit_on_wifi(tuning);
            run(&mut c, 3, [on_wifi(55), on_wifi(60)]);
            let d = run(&mut c, 5, [burst_on_wifi(80)]);
            assert!(matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
            assert!(d[0].capacity.is_some(), "{d:?}");
            let d = run(&mut c, 6, next.iter().map(|&rtt| on_wifi(rtt)));
            (c, d)
        };
        let (c, d) = after(Tuning::default(), &[40]);
        let gone = d[0].discarded.expect("discarded");
        assert_eq!((gone.viewer, gone.cap_bps), (1, None));
        assert_eq!(c.capacity, None);
        assert!(d[0].target_bps < 3_000_000, "the decrease stays: {d:?}");
        // A queue still there keeps it, whatever comes later
        let (c, d) = after(Tuning::default(), &[90, 10]);
        assert!(d.iter().all(|d| d.discarded.is_none()), "{d:?}");
        assert!(c.capacity.is_some());
        // As at aa7c515
        let (c, _) = after(Tuning::before_wifi_2(), &[40]);
        assert!(c.capacity.is_some());
    }

    #[test]
    fn test_at_most_one_capacity_is_discarded_in_30_s() {
        // The first at t=4; a burst `after` seconds later, the next RTT low again
        let second = |after: u32| {
            let mut c = three_mbit_on_wifi(Tuning::default());
            let d = run(&mut c, 3, [burst_on_wifi(80), on_wifi(20)]);
            assert!(d[1].discarded.is_some() && c.capacity.is_none(), "{d:?}");
            run(&mut c, 5, vec![on_wifi(5); after as usize - 1]);
            let d = run(&mut c, 4 + after, [burst_on_wifi(80), on_wifi(20)]);
            assert!(d[0].capacity.is_some(), "{d:?}");
            (c, d[1].discarded.is_some())
        };
        let (c, discarded) = second(30);
        assert!(discarded && c.capacity.is_none(), "30 s after");
        let (c, discarded) = second(29);
        assert!(!discarded && c.capacity.is_some(), "29 s after");

        // It stays until a probe passes...
        let mut probed = c.clone();
        let kept = c.capacity;
        let d = (35..95)
            .map(|t| {
                let held = probed.capacity;
                let d = run(&mut probed, t, [on_wifi(5)])[0];
                (held, d)
            })
            .find(|(_, d)| matches!(d.probe, Some(ProbeEvent::Passed { .. })));
        let (held, _) = d.expect("a probe that passes");
        assert_eq!((held, probed.capacity), (kept, None));

        // ...or a congestion measures the link again
        let mut again = c;
        run(&mut again, 35, [on_wifi(5); 4]);
        assert_eq!(again.capacity, kept);
        let d = run(&mut again, 39, [burst_on_wifi(80)]);
        assert!(d[0].capacity.is_some(), "{d:?}");
        assert_ne!(again.capacity, kept);
    }

    #[test]
    fn test_a_capacity_discarded_leaves_the_one_before_it() {
        let mut c = three_mbit_on_wifi(Tuning::default());
        let before = Some((3_500_000.0, Duration::ZERO));
        c.capacity = before;
        run(&mut c, 3, [burst_on_wifi(80)]);
        assert_ne!(c.capacity, before);
        let d = run(&mut c, 4, [on_wifi(20)]);
        let cap = d[0].discarded.expect("discarded").cap_bps.expect("a cap");
        assert_eq!(c.capacity, before);
        assert_eq!(cap, c.capacity_cap(3_500_000.0));
    }

    #[test]
    fn test_a_capacity_stays_without_an_rtt_in_3_s_or_with_another_viewer_in_trouble() {
        let blank = Sample {
            rtt: None,
            ..on_wifi(4)
        };
        let mut c = three_mbit_on_wifi(Tuning::default());
        run(&mut c, 3, [burst_on_wifi(80), blank, blank, blank, blank]);
        let d = run(&mut c, 8, [on_wifi(4)]);
        assert!(d[0].discarded.is_none() && c.capacity.is_some(), "{d:?}");
        let (c, d) = two_on_wifi(&[
            (burst_on_wifi(80), on_wifi(4)),
            (on_wifi(5), on_wifi(165)),
            (on_wifi(5), on_wifi(165)),
        ]);
        assert!(d.iter().all(|d| d.discarded.is_none()), "{d:?}");
        assert!(c.capacity.is_some());
    }

    #[test]
    fn test_content_far_under_the_target_measures_no_capacity() {
        // The session of 2026-12-24 at 334 s: 1.25 Mbit/s of content under a target of 4, a burst with
        // the RTT 80 ms over; the target went to 1.5 Mbit/s, and stayed
        let burst = |tuning: Tuning| {
            let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, tuning);
            let light = |s: Sample| Sample {
                bytes_sent: 1_250_000 / 8,
                ..s
            };
            run(&mut c, 0, [light(on_wifi(4)); 3]);
            c.target_bps = 4_000_000.0;
            run(&mut c, 3, [light(on_wifi(4)); 6]);
            let d = run(&mut c, 9, [light(burst_on_wifi(84))]);
            assert!(matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
            (d[0].target_bps, d[0].capacity.is_some())
        };
        assert_eq!(burst(Tuning::default()), (3_400_000, false));
        assert_eq!(burst(Tuning::before_wifi_2()), (1_500_000, true));
    }

    #[test]
    fn test_the_rtt_may_take_3_s_to_undo_a_decrease_no_more() {
        let blank = Sample {
            rtt: None,
            ..on_wifi(4)
        };
        let undone = |blanks: usize| {
            let mut c = three_mbit_on_wifi(Tuning::default());
            run(&mut c, 3, [on_wifi(165)]);
            let mut after = vec![blank; blanks];
            after.push(on_wifi(5));
            let d = run(&mut c, 4, after);
            matches!(d[blanks].action, Action::Undone(_))
        };
        assert!(undone(2), "3 s after");
        assert!(!undone(3), "4 s after");
    }

    #[test]
    fn test_a_second_decrease_within_30_s_of_one_undone_stays() {
        let mut c = three_mbit_on_wifi(Tuning::default());
        let d = run(&mut c, 3, [on_wifi(165), on_wifi(5)]);
        assert!(matches!(d[1].action, Action::Undone(_)), "{d:?}");
        // 29 s after the one undone at t=4
        run(&mut c, 5, [on_wifi(5); 28]);
        let d = run(&mut c, 33, [on_wifi(165), on_wifi(5), on_wifi(5)]);
        assert!(matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
        assert_eq!(d[0].stays, Some(29 * S), "and the log says why");
        assert!(d[0].capacity.is_some());
        assert!(
            d[1..]
                .iter()
                .all(|d| !matches!(d.action, Action::Undone(_))),
            "{d:?}"
        );
        assert!(
            d[2].target_bps < 3_000_000 && d[1].discarded.is_some() && c.capacity.is_none(),
            "the decrease stays, its capacity does not: {d:?}"
        );
        // The one after the 30 s may be undone again
        run(&mut c, 36, [on_wifi(5)]);
        let d = run(&mut c, 37, [on_wifi(165), on_wifi(5)]);
        assert_eq!(d[0].stays, None);
        assert!(matches!(d[1].action, Action::Undone(_)), "{d:?}");
    }

    #[test]
    fn test_a_decrease_with_a_queue_behind_it_stays() {
        let lossy = Sample {
            report_loss: Some(0.03),
            ..on_wifi(5)
        };
        let nacked = Sample {
            packets_asked: 20,
            ..on_wifi(5)
        };
        for (before, next, why) in [
            (4, on_wifi(60), "the next RTT is high too"),
            (4, lossy, "the next report lost packets"),
            (4, nacked, "packets are asked for again"),
            (60, on_wifi(5), "the RTT before it was already high"),
        ] {
            let mut c = three_mbit_on_wifi(Tuning::default());
            run(&mut c, 3, [on_wifi(before)]);
            let d = run(&mut c, 4, [on_wifi(165), next, on_wifi(5)]);
            assert!(
                matches!(d[0].action, Action::Decrease { .. }),
                "{why}: {d:?}"
            );
            assert_eq!(d[0].stays, None);
            assert!(
                d[1..]
                    .iter()
                    .all(|d| !matches!(d.action, Action::Undone(_))),
                "{why}: {d:?}"
            );
        }
    }

    #[test]
    fn test_an_rtt_over_3_s_old_is_no_evidence_of_a_queue() {
        // The session of 2026-12-23 at 78 s: a burst of loss, the last RTT 75 ms and 5 s old
        let at_loss = |tuning: Tuning, age: u32| {
            let mut c = three_mbit_on_wifi(tuning);
            let blank = Sample {
                rtt: None,
                ..on_wifi(4)
            };
            run(&mut c, 3, [on_wifi(75)]);
            run(&mut c, 4, vec![blank; age as usize - 1]);
            let burst = Sample {
                packets_asked: 60,
                report_loss: Some(0.15),
                received: Some((250, S)),
                ..blank
            };
            let d = run(&mut c, 3 + age, [burst, burst]);
            d.iter()
                .find(|d| matches!(d.action, Action::Decrease { .. }))
                .copied()
                .expect("the loss lowers the rate in any case")
        };
        assert!(at_loss(Tuning::default(), 2).capacity.is_some(), "2 s old");
        assert!(at_loss(Tuning::default(), 5).capacity.is_none(), "5 s old");
        assert!(at_loss(Tuning::before_wifi(), 5).capacity.is_some());
        // Nor does it keep a probe waiting: quiet without it
        let mut c = three_mbit_on_wifi(Tuning::default());
        run(&mut c, 3, [on_wifi(75)]);
        assert!(!c.viewers[&1].quiet(&c.tuning, false));
        let blank = Sample {
            rtt: None,
            ..on_wifi(4)
        };
        run(&mut c, 4, [blank; 4]);
        assert!(c.viewers[&1].quiet(&c.tuning, false));
    }

    /// At the capacity cap from t=6, a second in three with a lone RTT peak, `peak` ms over the 100
    /// at rest: the decisions, one a second, until a probe ends (or 90 s).
    fn at_the_cap_with_peaks(tuning: Tuning, peak: u64) -> Vec<Decision> {
        let mut c = eight_mbit_after_a_clean_6();
        c.tuning = tuning;
        run(&mut c, 5, [at_6_mbit(63, 500)]);
        if tuning.capacity_provisional {
            queue_confirmed(&mut c);
        }
        let mut d = Vec::new();
        for t in 6..96 {
            let s = Sample {
                rtt: Some(Duration::from_millis(
                    100 + if t % 3 == 0 { peak } else { 0 },
                )),
                ..quiet_at_cap()
            };
            let decision = run(&mut c, t, [s])[0];
            d.push(decision);
            if matches!(
                decision.probe,
                Some(ProbeEvent::Passed { .. } | ProbeEvent::Failed { .. })
            ) {
                break;
            }
        }
        d
    }

    #[test]
    fn test_a_probe_comes_out_with_lone_rtt_peaks_after_30_s_at_the_cap() {
        let started = |d: &[Decision]| {
            d.iter()
                .position(|d| matches!(d.probe, Some(ProbeEvent::Started { .. })))
        };
        let d = at_the_cap_with_peaks(Tuning::default(), 60);
        let at = started(&d).expect("a probe");
        let Some(ProbeEvent::Started { lenient, .. }) = d[at].probe else {
            unreachable!();
        };
        // The cap since t=5: lenient from t=35, and 10 s quiet by its rule
        assert!(lenient && (30..=42).contains(&at), "at {at}: {:?}", d[at]);
        // It passes over a peak of its own
        assert!(
            matches!(d.last().unwrap().probe, Some(ProbeEvent::Passed { .. })),
            "{:?}",
            &d[at..]
        );
        // Before, never
        let d = at_the_cap_with_peaks(Tuning::before_wifi(), 60);
        assert_eq!(started(&d), None);
    }

    #[test]
    fn test_a_peak_undone_at_the_cap_does_not_put_the_lenient_probe_off() {
        // At the cap from t=6 with a peak every third second, so no strict probe; at `peak_at` one of
        // 120 ms over the baseline, that lowers the rate, undone a second later. When the probe starts
        let probe_at = |peak_at: Option<u32>| {
            let mut c = eight_mbit_after_a_clean_6();
            run(&mut c, 5, [at_6_mbit(63, 500)]);
            queue_confirmed(&mut c);
            let mut undone = 0;
            for t in 6..96 {
                let over = match t {
                    _ if Some(t) == peak_at => 120,
                    _ if t % 3 == 0 && Some(t) != peak_at.map(|p| p + 1) => 40,
                    _ => 0,
                };
                let s = Sample {
                    rtt: Some(Duration::from_millis(100 + over)),
                    ..quiet_at_cap()
                };
                let d = run(&mut c, t, [s])[0];
                undone += u32::from(matches!(d.action, Action::Undone(_)));
                if matches!(d.probe, Some(ProbeEvent::Started { .. })) {
                    assert_eq!(undone, u32::from(peak_at.is_some()), "at {t}");
                    return t;
                }
            }
            panic!("no probe");
        };
        let without = probe_at(None);
        assert!((35..=47).contains(&without), "{without}");
        // Before the 30 s at the cap, and in the 10 s of quiet after them
        assert_eq!(probe_at(Some(20)), without);
        assert_eq!(probe_at(Some(without - 4)), without);
    }

    #[test]
    fn test_a_lenient_probe_still_fails_on_a_queue() {
        let v = |rises: &[u64], lost: f64| {
            let mut c = three_mbit_on_wifi(Tuning::default());
            let since: Vec<Sample> = rises
                .iter()
                .map(|&over| Sample {
                    report_loss: Some(lost),
                    ..on_wifi(4 + over)
                })
                .collect();
            run(&mut c, 3, since);
            let v = &c.viewers[&1];
            let since: Vec<_> = v
                .reports
                .iter()
                .filter(|(at, _, _)| *at > 2 * S)
                .map(|&(_, rtt, nacks)| (rtt, nacks))
                .collect();
            v.probe_queue(&since, &c.tuning).is_some()
        };
        assert!(!v(&[60, 5, 60, 5], 0.0), "lone peaks");
        assert!(!v(&[40, 40], 0.0), "two under 50 ms");
        assert!(v(&[5, 100], 0.0), "one of 100 ms");
        assert!(v(&[35, 55], 0.0), "a rise that goes on");
        assert!(v(&[5, 55], 0.03), "a peak in a report that lost packets");
    }

    #[test]
    fn test_a_probe_put_off_says_why_and_after_how_long() {
        let mut c = eight_mbit_after_a_clean_6();
        run(&mut c, 5, [at_6_mbit(63, 500)]);
        queue_confirmed(&mut c);
        run(&mut c, 6, [quiet_at_cap(); 8]);
        let peak = Sample {
            rtt: Some(140 * MS),
            ..quiet_at_cap()
        };
        let d = run(&mut c, 14, [peak, quiet_at_cap(), quiet_at_cap(), peak]);
        let Some(ProbeEvent::PutOff {
            cause: Some((1, Signal::Rtt { now, .. })),
            quiet,
        }) = d[0].probe
        else {
            panic!("{:?}", d[0]);
        };
        assert_eq!(now, 140 * MS);
        assert!((5 * S..10 * S).contains(&quiet), "{quiet:?}");
        // Two seconds of quiet are not worth a line
        assert!(d[1..].iter().all(|d| d.probe.is_none()), "{d:?}");
    }

    fn quiet_at_cap() -> Sample {
        Sample {
            received: Some((450, S)),
            ..at_rate(4_300_000)
        }
    }

    #[test]
    fn test_ten_s_quiet_at_the_cap_starts_a_probe_25_percent_over_without_the_boost() {
        let (c, d, cap) = capped_until_a_probe();
        let first_at_cap = d
            .iter()
            .position(|d| matches!(d.hold, Some(HoldReason::Capacity { .. })))
            .expect("at the cap");
        let probe = d.len() - 1;
        assert_eq!(probe - first_at_cap, 10, "{d:?}");
        let Some(ProbeEvent::Started {
            from_bps, to_bps, ..
        }) = d[probe].probe
        else {
            panic!("{:?}", d[probe]);
        };
        assert_eq!(from_bps, cap);
        assert!((to_bps - cap * 1.25).abs() < 1.0);
        assert_eq!(d[probe].target_bps, (cap * 1.25).round() as u32);
        assert!(!c.keyframe_boost());
    }

    #[test]
    fn test_a_probe_quiet_for_two_reports_passes_and_the_target_climbs_past_the_old_cap() {
        let (mut c, d, cap) = capped_until_a_probe();
        let t = 6 + d.len() as u32;
        let probing = Sample {
            received: Some((560, S)),
            ..at_rate(5_400_000)
        };
        let d = run(&mut c, t, (0..5).map(|_| probing));
        assert_eq!(d[0].hold, Some(HoldReason::Probing));
        assert!(
            matches!(d[1].probe, Some(ProbeEvent::Passed { .. })),
            "two reports, 2 s: {d:?}"
        );
        assert!(c.keyframe_boost());
        assert_eq!(d[2].action, Action::Increase);
        assert!(f64::from(d[4].target_bps) > cap * 1.25 + 500_000.0, "{d:?}");
    }

    #[test]
    fn test_a_probe_with_the_rtt_over_50_ms_goes_back_records_and_doubles_the_wait() {
        let (mut c, d, cap) = capped_until_a_probe();
        // The strict probe's rules: 40 s of waiting would make the third one lenient
        c.tuning.lenient_probe_after = None;
        let mut t = 6 + d.len() as u32;
        let queued = Sample {
            rtt: Some(170 * MS),
            received: Some((480, S)),
            ..at_rate(5_400_000)
        };
        let mut waits = Vec::new();
        for _ in 0..3 {
            let d = run(&mut c, t, [queued])[0];
            let Some(ProbeEvent::Failed {
                signal: Some(Signal::Rtt { .. }),
                back_to_bps,
                capacity: Some(_),
                next_wait,
                ..
            }) = d.probe
            else {
                panic!("{d:?}");
            };
            assert_eq!(d.action, Action::ProbeEnded);
            // Back where it was, not 0.85 of the probe
            assert_eq!(back_to_bps, cap);
            assert_eq!(d.target_bps, cap.round() as u32);
            waits.push(next_wait);
            // Quiet at the cap until the next probe
            t += 1;
            let start = t;
            loop {
                let d = run(&mut c, t, [quiet_at_cap()])[0];
                t += 1;
                if d.action == Action::Probe {
                    assert!(S * (t - start) >= next_wait, "{t} {start} {next_wait:?}");
                    break;
                }
                assert!(t < start + 60, "no probe");
            }
        }
        assert_eq!(waits, [20 * S, 40 * S, 40 * S]);
    }

    #[test]
    fn test_a_probe_with_the_rtt_30_to_50_ms_over_ends_without_a_measure() {
        let (mut c, d, cap) = capped_until_a_probe();
        let t = 6 + d.len() as u32;
        let rising = Sample {
            rtt: Some(140 * MS),
            ..at_rate(5_400_000)
        };
        let d = run(&mut c, t, [rising])[0];
        assert!(
            matches!(
                d.probe,
                Some(ProbeEvent::Failed {
                    capacity: None,
                    next_wait,
                    ..
                }) if next_wait == 20 * S
            ),
            "{d:?}"
        );
        assert_eq!(d.target_bps, cap.round() as u32);
    }

    /// A second at the ceiling with `asked` of 250 packets NACKed, the browser receiving
    /// `received` of the 250 it expected between its reports, the RTT `rtt_ms`.
    fn nacked(asked: u64, received: u64, rtt_ms: u64) -> Sample {
        Sample {
            report_loss: Some(1.0 - received as f64 / 250.0),
            received: Some((received, S)),
            expected: Some(250),
            rtt: Some(Duration::from_millis(rtt_ms)),
            ..sample(asked)
        }
    }

    #[test]
    fn test_nacks_for_packets_the_browser_got_are_not_congestion() {
        // I1: reordering, 30% NACKed, every packet there by the next report, RTT at baseline
        let mut c = at_ceiling();
        let d = run(&mut c, 0, (0..10).map(|_| nacked(75, 250, 100)));
        assert!(d.iter().all(|d| d.target_bps == 4_000_000), "{d:?}");
        assert!(
            d.iter()
                .all(|d| !matches!(d.action, Action::Decrease { .. }))
        );
        assert_eq!(d[9].hold, Some(HoldReason::Ceiling));
        // As at item 44, every NACK counted
        let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, Tuning::item_44());
        c.target_bps = 4_000_000.0;
        let d = run(&mut c, 0, (0..3).map(|_| nacked(75, 250, 100)));
        assert!(matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
    }

    #[test]
    fn test_nacks_count_with_the_browser_losing_two_report_intervals_in_a_row() {
        let mut c = at_ceiling();
        // 10% NACKed and lost: the first interval alone could be packets late at the report
        let d = run(&mut c, 0, [nacked(25, 225, 100)]);
        assert!(!matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
        let d = run(&mut c, 1, [nacked(25, 225, 100)]);
        assert!(
            matches!(
                d[0].action,
                Action::Decrease {
                    signal: Signal::Nacks(_),
                    ..
                }
            ),
            "{d:?}"
        );
        // Lost in one interval, found in the next (reordered past a report): no decrease
        let mut c = at_ceiling();
        let d = run(&mut c, 0, [nacked(25, 225, 100), nacked(25, 250, 100)]);
        assert!(
            d.iter()
                .all(|d| !matches!(d.action, Action::Decrease { .. })),
            "{d:?}"
        );
    }

    #[test]
    fn test_nacks_count_with_the_rtt_50_ms_over_its_baseline() {
        let mut c = at_ceiling();
        run(&mut c, 0, [nacked(0, 250, 100)]);
        // Nothing lost, but a queue: 60 ms over (not 100, not a step of 80: the NACKs decide)
        let d = run(&mut c, 1, [nacked(25, 250, 160)]);
        assert!(
            matches!(
                d[0].action,
                Action::Decrease {
                    signal: Signal::Nacks(_),
                    ..
                }
            ),
            "{d:?}"
        );
        // 40 ms over: I1's jitter alone reaches that, no decrease
        let mut c = at_ceiling();
        run(&mut c, 0, [nacked(0, 250, 100)]);
        let d = run(&mut c, 1, [nacked(25, 250, 140)]);
        assert!(!matches!(d[0].action, Action::Decrease { .. }), "{d:?}");
    }

    #[test]
    fn test_keyframes_pass_at_the_boost_only_with_a_clean_rtt() {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..10).map(|_| sample(0)));
        assert!(c.keyframe_boost());
        // 60 ms over the baseline: the queue grows, keyframes at the sustained rate
        let mut queued = sample(0);
        queued.rtt = Some(160 * MS);
        run(&mut c, 10, [queued]);
        assert!(!c.keyframe_boost());
        run(&mut c, 11, [sample(0)]);
        assert!(c.keyframe_boost());
        // The same rise right after a keyframe is its own burst: the boost stays
        let idr = Sample {
            keyframe: true,
            keyframe_bytes: 87_000,
            ..sample(0)
        };
        run(&mut c, 12, [idr, queued]);
        assert!(c.keyframe_boost());
        // Without the rule, always
        let mut always = RateController::new(
            FLOOR_1080P30_BPS,
            4_000_000,
            Tuning {
                boost_needs_clean_rtt: false,
                ..Tuning::default()
            },
        );
        run(&mut always, 0, (0..10).map(|_| sample(0)));
        run(&mut always, 10, [queued]);
        assert!(always.keyframe_boost());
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
        // Without the capacity memory (it would go lower still: see its own tests)
        let mut c = plain_at(4_000_000);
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
    fn test_one_new_report_100_ms_over_the_rtt_baseline_lowers_the_rate_once() {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..10).map(|_| sample(0)));
        let mut late = sample(0);
        late.rtt = Some(210 * MS);
        // The same report seen again (no new one) does not count twice
        let repeated = Sample {
            new_report: false,
            ..late
        };
        let d = run(&mut c, 10, [late, repeated, repeated, late]);
        assert!(matches!(
            d[0].action,
            Action::Decrease {
                signal: Signal::Rtt { .. },
                ..
            }
        ));
        // The same report again costs nothing more: it was acted on; the RTT still holds the
        // climb
        for d in &d[1..3] {
            assert!(matches!(d.hold, Some(HoldReason::NotClean { .. })), "{d:?}");
        }
        assert!(matches!(
            d[3].action,
            Action::Decrease {
                signal: Signal::Rtt { .. },
                ..
            }
        ));
    }

    #[test]
    fn test_an_rtt_rise_of_80_ms_between_two_reports_lowers_the_rate() {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..10).map(|_| sample(0)));
        let mut rising = sample(0);
        rising.rtt = Some(110 * MS);
        let mut risen = sample(0);
        // 85 ms over the report before, under the baseline's 100 ms
        risen.rtt = Some(195 * MS);
        let d = run(&mut c, 10, [rising, risen]);
        assert!(!matches!(d[0].action, Action::Decrease { .. }));
        assert_eq!(
            d[1].action,
            Action::Decrease {
                viewer: 1,
                signal: Signal::RttStep {
                    from: 110 * MS,
                    to: 195 * MS
                }
            }
        );
    }

    #[test]
    fn test_after_a_keyframe_an_rtt_rise_needs_two_reports_unless_the_p_frames_overrun() {
        // The IDR's own burst: one report 110 ms over is not congestion yet
        let mut c = at_ceiling();
        run(&mut c, 0, (0..10).map(|_| sample(0)));
        let idr = Sample {
            keyframe: true,
            keyframe_bytes: 87_000,
            ..sample(0)
        };
        let mut late = sample(0);
        late.rtt = Some(210 * MS);
        let d = run(&mut c, 10, [idr, late, late]);
        assert!(
            matches!(d[1].hold, Some(HoldReason::NotClean { .. })),
            "{d:?}"
        );
        assert!(matches!(d[2].action, Action::Decrease { .. }));

        // The same, but the reports say only 1.44 Mbit/s got through while the P frames alone
        // send ~2 over the window: the queue grows on its own, one report is enough
        let mut c = at_ceiling();
        run(&mut c, 0, (0..10).map(|_| sample(0)));
        let got = |s: Sample| Sample {
            // 150 packets of 1 200 bytes in a second
            received: Some((150, S)),
            ..s
        };
        let d = run(&mut c, 10, [got(idr), got(late)]);
        assert!(matches!(d[1].action, Action::Decrease { .. }), "{d:?}");
    }

    #[test]
    fn test_the_jitter_needs_two_reports_and_a_backing() {
        // The jitter needs the RTT 50 ms over its baseline (or NACKs at 2%) beside it, for two
        // new reports. 15 clean seconds first: the jitter baseline (5 ms) starts at 10 s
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
        let mut c = plain_at(4_000_000);
        run(&mut c, 0, (0..10).map(|_| sample(0)));
        // The RTT goes from 100 to 300 ms and stays: congestion at first (one report is
        // enough), then, once the last 100 ms report is 30 s old, the new normal
        let mut far = sample(0);
        far.rtt = Some(300 * MS);
        let d = run(&mut c, 10, (0..45).map(|_| far));
        assert!(matches!(
            d[0].action,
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
    fn test_climbs_6_percent_of_the_ceiling_per_second_from_the_floor_to_the_ceiling() {
        let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, Tuning::before_fast_start());
        // Sending 3 Mbit/s: the cap (4.5) is over the ceiling
        let d = run(&mut c, 0, (0..20).map(|_| at_rate(3_000_000)));
        // The first tick has no elapsed time; then +240 kbit/s per second from 1.5 Mbit/s
        // (before any congestion); at the ceiling at the eleventh second (5%/s: the
        // thirteenth, 2.5 s more than from the old 2 Mbit/s start)
        assert_eq!(d[0].target_bps, 1_500_000);
        assert_eq!(d[1].target_bps, 1_740_000);
        assert_eq!(d[10].target_bps, 3_900_000);
        assert_eq!(d[11].target_bps, 4_000_000, "capped at the ceiling");
        assert!(d[11].at_limit);
        // The same with the plain 5%/s
        let mut c = plain_at(FLOOR_1080P30_BPS);
        let d = run(&mut c, 0, (0..20).map(|_| at_rate(3_000_000)));
        assert_eq!(d[1].target_bps, 1_700_000);
        assert_eq!(d[13].target_bps, 4_000_000);
    }

    /// `--bitrate 6M` on a clean link: how far the target goes with an encoder that sends `share`
    /// of it (the VBR aims at 0.7), and when it gets there.
    fn climb_to_6_mbit(share: f64) -> (u32, Option<usize>) {
        let mut c = RateController::new(FLOOR_1080P30_BPS, 6_000_000, Tuning::default());
        let mut reached = None;
        for second in 0..180 {
            let sent = (f64::from(c.target_bps()) * share) as u64;
            let d = run(&mut c, second, [at_rate(sent)]);
            if d[0].target_bps == 6_000_000 {
                reached.get_or_insert(second as usize);
            }
        }
        (c.target_bps(), reached)
    }

    #[test]
    fn test_a_6_mbit_ceiling_is_reached_only_with_content_that_fills_the_target() {
        // Filling it: x1.25 a second up to 4.5 Mbit/s, then 360 kbit/s more each second
        assert_eq!(climb_to_6_mbit(1.0), (6_000_000, Some(10)));
        // At the VBR's own average the cap (1.5 x what is sent) is 5% over the target: slower
        let (target, reached) = climb_to_6_mbit(0.7);
        assert_eq!(target, 6_000_000);
        assert!(
            reached.is_some_and(|s| (25..=40).contains(&s)),
            "{reached:?}"
        );
        // Under 2/3 of it the cap is under the target: it stays where it is
        assert_eq!(climb_to_6_mbit(0.6), (FLOOR_1080P30_BPS, None));
    }

    #[test]
    fn test_no_climb_during_the_wait_after_a_decrease() {
        let mut c = plain_at(4_000_000);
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
        let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, Tuning::before_fast_start());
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
        assert!(d[4..].iter().all(|d| d.target_bps >= after), "never lower");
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
        let mut c = plain_at(4_000_000);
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
        let mut c = plain_at(4_000_000);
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
        let mut c = plain_at(4_000_000);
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
        // (the report losing them too: NACKs alone count only as much as the browser lost)
        let lossy = Sample {
            report_loss: Some(0.1),
            ..still(14)
        };
        let d = run(&mut c, 15, [lossy]);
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
        assert_eq!(d[expired].target_bps, FREEZE_EXPIRY_BPS);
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
        assert_eq!(d[expired].target_bps, FREEZE_EXPIRY_BPS);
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
            d[expired..]
                .iter()
                .all(|d| d.target_bps == FREEZE_EXPIRY_BPS),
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
        let mut c = plain_at(2_000_000);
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
        // floor (1.5 Mbit/s), the start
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
        assert_eq!(d[3].target_bps, FLOOR_1080P30_BPS);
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
            capacity: None,
            probe: None,
            discarded: None,
            stays: None,
            fast_start_over: None,
            at_limit: false,
        }
    }

    #[test]
    fn test_applier_reaches_the_ceiling_and_the_floor_however_close() {
        let mut a = RateApplier::new(3_900_000);
        // 2.6% away: under the 5% step, but the ceiling moves no further
        let near = decision(4_000_000, Action::Increase);
        assert_eq!(a.update(S, &near), None);
        let top = Decision {
            at_limit: true,
            ..near
        };
        assert_eq!(a.update(2 * S, &top).map(|c| c.to_bps), Some(4_000_000));
        assert_eq!(a.applied_bps(), 4_000_000);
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

    /// Drives an applier as the serve loop does, for `seconds`: a tick every `period`, each
    /// `jitter` early or late at most (a fixed pseudo-random sequence), with a decision 10%
    /// away from the rate applied (a change always wanted); with `wakeups`, the loop's wakeup
    /// at [`RateApplier::due_at`] too, up to 2 ms late, when it comes before the next tick.
    /// The times of the changes.
    fn applier_cadence(
        period: Duration,
        jitter: Duration,
        wakeups: bool,
        seconds: u32,
    ) -> Vec<Duration> {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let mut a = RateApplier::new(2_000_000);
        let mut changes = Vec::new();
        let ticks = (S * seconds).as_millis() / period.as_millis();
        for k in 1..=ticks as u32 {
            let tick = period * k - jitter + jitter.mul_f64(2.0 * unit());
            if wakeups && let Some(due) = a.due_at() {
                let at = due + (2 * MS).mul_f64(unit());
                if at < tick && a.retry(at).is_some() {
                    changes.push(at);
                }
            }
            let target = if a.applied_bps() == 2_000_000 {
                2_200_000
            } else {
                2_000_000
            };
            if a.update(tick, &decision(target, Action::Hold)).is_some() {
                changes.push(tick);
            }
        }
        changes
    }

    /// The gaps between consecutive changes: shortest, longest.
    fn gaps(changes: &[Duration]) -> (Duration, Duration) {
        let gaps: Vec<Duration> = changes.windows(2).map(|w| w[1] - w[0]).collect();
        (
            gaps.iter().copied().min().unwrap_or_default(),
            gaps.iter().copied().max().unwrap_or_default(),
        )
    }

    #[test]
    fn test_applier_keeps_one_second_on_the_clock_with_100_ms_ticks_20_ms_off() {
        let changes = applier_cadence(100 * MS, 20 * MS, true, 60);
        let (shortest, longest) = gaps(&changes);
        // Never two changes within a second, never one more than ~0.1 s after it
        assert!(shortest >= RateApplier::MIN_INTERVAL, "{shortest:?}");
        assert!(longest <= 1100 * MS, "{longest:?}");
        assert!(changes.len() >= 58, "{}", changes.len());
    }

    #[test]
    fn test_applier_keeps_one_second_on_the_clock_with_1_s_ticks_20_ms_off() {
        // The serve loop's ticks: a change held back by a few ms goes out then, not at the next
        // tick
        let changes = applier_cadence(S, 20 * MS, true, 60);
        let (shortest, longest) = gaps(&changes);
        assert!(shortest >= RateApplier::MIN_INTERVAL, "{shortest:?}");
        assert!(longest <= 1100 * MS, "{longest:?}");
        // Without the wakeup (as before item 42), about one tick in two came a little under
        // 1 s after the change and left it to the next: 2 s
        let ticks_only = applier_cadence(S, 20 * MS, false, 60);
        let (shortest, longest) = gaps(&ticks_only);
        assert!(shortest >= RateApplier::MIN_INTERVAL, "{shortest:?}");
        assert!(longest >= 1900 * MS, "{longest:?}");
        assert!(ticks_only.len() < 50, "{}", ticks_only.len());
    }

    #[test]
    fn test_applier_due_only_while_the_interval_holds_a_change_back() {
        let mut a = RateApplier::new(2_000_000);
        assert_eq!(a.due_at(), None);
        assert!(a.update(S, &decision(1_700_000, Action::Hold)).is_some());
        // Under 5% away: nothing to wait for
        assert_eq!(
            a.update(S + 999 * MS, &decision(1_750_000, Action::Hold)),
            None
        );
        assert_eq!(a.due_at(), None);
        // Far enough, 1 ms short of the interval: due at 2 s, and only then
        assert_eq!(
            a.update(S + 999 * MS, &decision(1_445_000, Action::Hold)),
            None
        );
        assert_eq!(a.due_at(), Some(2 * S));
        assert_eq!(a.retry(S + 999 * MS), None);
        let change = a.retry(2 * S).expect("the change held back");
        assert_eq!((change.from_bps, change.to_bps), (1_700_000, 1_445_000));
        assert_eq!(a.due_at(), None);
        assert_eq!(a.retry(3 * S), None);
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
                // Absent before 2026-12-16
                received: int("rcv").zip(fields.get("rcv_ms").and_then(|v| ms(v))),
                // Absent before item 45
                expected: int("exp"),
                // Absent before 2026-12-17's: the one report seen was all that was kept
                reports: int("rrs").map_or(u32::from(report), |n| n as u32),
                rtt_from_earlier: int("rtt_earlier_rr") == Some(1),
                rtt_age: fields
                    .get("rtt_age_ms")
                    .and_then(|v| ms(v))
                    .unwrap_or_default(),
                // Absent before 2026-12-29
                rtt_lowest: fields.get("rtt_low_ms").and_then(|v| ms(v)),
                interval_losses: {
                    let each = fields
                        .get("own_loss_pct")
                        .copied()
                        .unwrap_or("-")
                        .split('/');
                    let mut each = each.filter_map(|v| Some(v.parse::<f64>().ok()? / 100.0));
                    match (each.next(), each.next()) {
                        (one, None) => [None, one],
                        two => two.into(),
                    }
                },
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
            rtt_lowest: Some(Duration::from_micros(98_200)),
            jitter: Some(Duration::from_micros(5_300)),
            report_loss: Some(0.0125),
            keyframe: true,
            keyframe_bytes: 87_000,
            received: Some((240, S)),
            expected: Some(243),
            reports: 2,
            rtt_age: 640 * MS,
            rtt_from_earlier: true,
            interval_losses: [Some(0.02), Some(0.0)],
            ..sample(7)
        };
        let unheard = Sample {
            at: S,
            new_report: false,
            ..at_rate(1_500_000)
        };
        c.observe(1, first);
        c.observe(2, unheard);
        let marks = crate::proactive_idr::Marks {
            too_old: 12,
            too_old_span: Some((Duration::from_millis(7_420), Duration::from_millis(7_930))),
            lossy_reports: vec![(Duration::from_millis(7_610), 0.209)],
        };
        let line = c.signals_line(
            382 * MS,
            &[(1, first, marks), (2, unheard, Default::default())],
        );
        assert_eq!(
            line,
            "rate: signals: wait_ms=382.0 | v=1 sent=250 bytes=300000 kf=1 kf_bytes=87000 \
             asked=7 nack_pct=2.80 report=1 rtt_ms=100.4 rtt_base_ms=98.2 jitter_ms=5.3 \
             jitter_base_ms=- loss_pct=1.25 rcv=240 rcv_ms=1000.0 exp=243 rrs=2 \
             rtt_earlier_rr=1 rtt_age_ms=640.0 rtt_low_ms=98.2 own_loss_pct=2.00/0.00 too_old=12 \
             too_old_s=7.42-7.93 lossy_rr_s=7.61:20.9% | v=2 sent=156 \
             bytes=187500 kf=0 kf_bytes=0 \
             asked=0 nack_pct=0.00 report=0 rtt_ms=- rtt_base_ms=- jitter_ms=- \
             jitter_base_ms=- loss_pct=- rcv=- rcv_ms=- exp=- rrs=0 rtt_earlier_rr=- \
             rtt_age_ms=- rtt_low_ms=- own_loss_pct=- too_old=0 too_old_s=- lossy_rr_s=-"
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
    /// With SS_REPLAY_BEFORE_WIFI set, the controller as [`Tuning::before_wifi`]; with
    /// SS_REPLAY_BEFORE_WIFI_2, as [`Tuning::before_wifi_2`].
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
        let tuning = if std::env::var_os("SS_REPLAY_BEFORE_WIFI").is_some() {
            Tuning::before_wifi()
        } else if std::env::var_os("SS_REPLAY_BEFORE_WIFI_2").is_some() {
            Tuning::before_wifi_2()
        } else {
            Tuning::default()
        };
        let mut c = RateController::new(FLOOR_1080P30_BPS, ceiling, tuning);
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
                        ..Sample::default()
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
