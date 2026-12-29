//! Closed-loop simulator of the rate adaptation: no GPU, no network, no clock.
//!
//! The streamer's own decisions run as they are: the rate controller and its applier (this
//! build's [`rate_adapt`](crate::rate_adapt) through [`Current`]; the frozen copy of 7490a6f's,
//! the "before" of items 39-48, left in item 49: what it did is recorded below and in
//! [`RECORDED_7490A6F_STALLS`]), the session's pacer and queue limit
//! ([`send_pacer`](crate::send_pacer)), the encoder's backpressure and IDR scheduling
//! (`vaapi_encoder::pacer::FramePacer`, `vaapi_encoder::schedule::IdrScheduler`), the NACK
//! responder's rules and budget ([`resend_rules`](crate::resend_rules)) and the IDR before the
//! browser's PLI ([`proactive_idr`](crate::proactive_idr)). Around them, a model:
//! - the screen: a moving page (motion.html#medium), a new picture every 1/60 s as KWin sends
//!   it; the encoder takes at most 30 a second ([`Model::fps`]);
//! - the encoder as a producer: a P frame of max(target, what QP 42 allows, ~3.4 Mbit/s) / fps
//!   (~14 KB at 30 fps, ±20%), an IDR of ~87 KB (±10%) when the scheduler says (every 120
//!   frames, on request), out ~11 ms after the poll; its frame rate falls only through the
//!   backpressure (frames skipped);
//! - the session: the broadcast channel (30 NALs), the keyframe gate, the queue limit (drop
//!   until the next SPS, a Lag request at most once a second), the token bucket; its packets
//!   (RTP payload at most 1188 bytes) leave at the bucket's times, resends at once;
//! - the bottleneck as netem + tbf on the host side: netem's loss when asked (random, or
//!   Gilbert-Elliott bursts as `loss gemodel`), then a FIFO at the link rate whose buffer holds
//!   400 ms of it plus the 4000-byte burst (tbf's `latency 400ms burst 32kbit`), dropping what
//!   does not fit; each packet counts its RTP bytes plus 52 (SRTP tag, UDP, IPv4, Ethernet);
//!   50 ms each way besides, on the way out with netem's jitter (uniform, reordering) or slots
//!   (in order) when asked ([`Delay`]);
//! - RTCP: a sender report every second through the same bottleneck, a receiver report every
//!   0.5-1.5 s (libwebrtc's video interval) back with no queue; the RTT is the sender report's
//!   way out (queue included) plus the receiver report's way back, as the real one, and a
//!   report that echoes the same sender report as the one before carries none (`feedback`); each
//!   sample takes every report since the one before, as the streamer's
//!   ([`Sample::with_reports`]);
//!   the report's highest sequence number and cumulative loss give the packets received;
//! - the browser (libwebrtc's receiver, simplified): the RFC 3550 jitter between frames, the
//!   report's loss fraction from its cumulative loss, NACKs as libwebrtc's `NackRequester`: a
//!   gap's packets at once, again every 100 ms (its RTT without one), for as long as it lacks
//!   them (item 50: 100 times at most), none for packets before a frame that was decoded; a decoder
//!   that shows a frame when it and the chain before it are whole, freezes on a frame it lacks
//!   until that frame completes or a later IDR is whole, and asks for a keyframe (PLI) after 3 s
//!   without a frame to show (200 ms before its first keyframe; not while keyframe packets are
//!   arriving).
//!
//! NACKs under reordering (item 48): libwebrtc's `NackRequester` would hold a gap's NACK until
//! the median reordering distance has passed, but its reordering statistics are never updated
//! (`OnReceivedPacket`: `is_retransmitted = true`, "which will cause the reordering statistics
//! to never be updated"; read in a GitHub fork of webrtc, revision unknown): the wait is always
//! 0, and every packet that a later one overtakes is asked for at once. Item 43 modelled the
//! histogram: ~39% of I1's packets NACKed at the floor, ~60% at 4 Mbit/s. The netem run of I1
//! on 2026-12-17: 74.6% in all, 76-77% in the 10 s windows at ~4 Mbit/s (400-430 packets/s),
//! 64% in the first (the start at the floor); with the wait at 0, 77% at 4 Mbit/s fixed (seeds
//! 1-3). netem's `delay 50ms 20ms` is uniform over 30-70 ms (measured in a network namespace:
//! sd 11.7 ms, flat 5 ms bins), as modelled. The SPS and PPS go in one STAP-A packet in front
//! of the IDR, as `rtp::RtpStamper` sends them.
//!
//! Holding a NACK's answer (item 48, evaluated here only: `ResendHold`, the example's
//! `--resend-hold`), 10 seeds. Every resend on I1 is of a packet that arrives anyway: ~555
//! kbit/s, most of the 15% budget at 4 Mbit/s (600 kbit/s; the netem run: 3290 KB in 58 s,
//! ~454 kbit/s, 10916 NACKed packets over budget). Answering only a sequence number asked for
//! again (libwebrtc asks again after its RTT) resends nothing on I1, and a lost packet's
//! repair takes one more round: median from the original leaving to the resend arriving 152 ->
//! 262 ms on G, 152 -> 266 ms on J, 181 -> 291 ms on A; G one 1 s stall (none at once), I1's
//! PLIs 0.9 -> 1.8 a run. The packet's age at the NACK does not tell a late packet from a lost
//! one (both NACKs come about an RTT after the packet left): answering at once when it left
//! more than the RTT + 20/35/50 ms ago behaves as the repeat (I1 19, 0, 0 kbit/s resent).
//! Holding every answer 20-50 ms saves nothing (I1 548-551 kbit/s), adds the delay to every
//! repair, and resends more (G 39 -> 75 kbit/s: the browser's next ask comes before the held
//! answer, and both go).
//!
//! The serve loop around the controller: a tick every second on average, each up to 20 ms early
//! or late, and, for this build's applier, a wakeup (up to 2 ms late) when its 1 s interval
//! held a change back (`RateApplier::due_at`).
//!
//! Time is event-driven: each event at its exact time (the encoder's 33.3 ms interval cut to
//! 10 ms steps would make 30 fps 25), and the state (queue, decoded frames, the PLI timer) is
//! looked at every [`Model::step`] (10 ms). Random numbers come from fixed seeds: a run is
//! reproducible, and the loss pattern and frame sizes do not depend on the controller.
//!
//! What it leaves out: the CPU, the encoder's own rate control (the production rule above
//! stands for it), the browser's jitter buffer and render timing, its exact PLI rules, more
//! than one viewer.
//!
//! The links without a rate limit (item 43, before the netem runs of 2026-12-17), 10 seeds,
//! this build's controller and 7490a6f's:
//! - I1 (50 ms ± 20 ms, reordering): the RTT spreads 39 ms at most, no decrease for the RTT
//!   or the jitter; but the NACKs (~39% of the packets in item 43's model, ~76% since item 48's
//!   and in the netem run) kept both controllers at the floor the whole run (the goodput the
//!   same: ~2.0 Mbit/s; 7490a6f's still does). Item 45: NACKs count only as far as the browser
//!   loses by its own count (or with the RTT over its baseline by more than 50 ms), and I1
//!   holds the ceiling with no decrease, ~4.2 Mbit/s of goodput from 20 s on. Open, not looked
//!   into: with the phone's 5 reports a second ([`Model::five_reports_a_second`]) the target's
//!   mean from 20 s on falls from 4.00 to 3.54 Mbit/s, and did before the Wi-Fi changes
//!   (9aa5527). Every resend
//!   there is of a packet that arrived anyway: ~555 kbit/s, most of the resend budget (15% of
//!   the 4 Mbit/s target, 600 kbit/s);
//! - I2 (slots 20 ± 10 ms, in order): RTT spread 43 ms at most, no NACK, no decrease;
//! - J (gemodel 1% 30% 70% 0.1%, ~2.4% NACKed): every decrease came from NACKs at 2% or more
//!   at the last two reports. The capacity memory takes such a decrease (bursts on a link
//!   with room) for the link's capacity and holds the target under it for 60 s: 3.75 Mbit/s
//!   of goodput from 20 s on against 4.05 with 7490a6f's, 2.0 at worst (a seed held at the
//!   floor). Read with 30% lost in the bad state (if netem takes the third number as `h`),
//!   J loses ~1.1% and nothing decreases. Item 44 records no capacity without a queue, and
//!   with item 45 no seed decreases at 70% either (goodput 4.17 Mbit/s mean, 4.19 at 30%).
//!   The scenario keeps 70% (`--j-bad X` for the other reading): which reading netem's
//!   gemodel line gives is confirmed only by the receiver reports' loss in a real J run.
//!
//! Calibration (2026-12-16) against the netem runs of 2026-12-15 with commit 7490a6f, A at
//! 01:54 and E2 at 01:56, the controller of 7490a6f, seeds 1-5 (recorded in brackets). That
//! controller left in item 49: this check no longer runs (the model's calibration that still
//! runs is item 46's, this build's controller against the netem runs of 2026-12-17):
//! - A: 11-15 decreases (12), in groups every ~9-13 s; the target from 12 s on between
//!   1.50-1.55 and 2.48-2.74 Mbit/s (1.59 and 2.79); 19-23 RTT reports within 50 ms of the
//!   lowest and 11-23 at 300 ms or more over it (18 and 20);
//! - E2: 12-14 decreases (10); between 1.50-1.52 and 2.30-2.50 (1.52 and 2.53); RTT 9-14 and
//!   23-31 (10 and 24); the first RTT already ~360 ms and the baseline held there until ~11 s
//!   (346 ms, 12.8 s); 8.8-10.8 fps, 7-10 PLI/min, 25-33 s of stalls (10.1, 9.4, 27.5);
//! - C: the ceiling at 10 s (11 s), no decrease, no loss.
//!
//! Those were with the controller's ticks exactly 1 s apart. Since item 42 the ticks are up to
//! 20 ms early or late ([`Model::tick_jitter`]), as the serve loop's are, and 7490a6f's applier
//! then leaves about one change in two to the tick after (the recorded C's 2 s climb steps):
//! A 11-12 decreases, the target between 1.53-1.62 and 2.54-2.89 Mbit/s, RTT 19-23 and 15-26,
//! 13-18 fps, 3-6 PLI/min, 14-24 s of stalls; E2 11-13, 1.50-1.51 and 2.30-2.50, RTT 7-20 and
//! 23-34, 7.4-11.5 fps, 6-10 PLI/min, 25-37 s of stalls; C never quite at the ceiling in 7 of
//! 10 seeds (a last step under 5%, which that applier never makes).
//!
//! Known gap then: A's picture was milder here (13-19 fps, 2-6 PLI/min, 10-23 s of stalls;
//! recorded 11.8, 10.4 and 26): the real browser lost more packets for good (5.7% of the packets
//! NACKed against 2.6% here with seed 1) and asked ~25 times for each, where this one asked 5-6
//! (10 at most, until item 50).
//!
//! The first overflow (item 50), against the four netem runs of E2 of 2026-12-17 (stalls of 0,
//! 4.0 and 4.0 s with 8e4407c, 1.0 s with 0dc4d80). The model already stalled for either
//! nothing or 3.5-4.5 s; two things it had wrong, corrected:
//! - the controller's first tick came 0.7 s after the join in every seed; the serve loop's
//!   ticks run since before it, and the recorded ones came 0.12 to 0.95 s after: anywhere in
//!   the second now, by the seed (`first_tick_anywhere`);
//! - the browser gave a packet up after 10 NACKs; the recorded one asked 32-34 times for each
//!   packet it lost, without a pause until the next keyframe (2573 and 2804 for 81 and 82): no
//!   limit that matters now (`nack_retries`). "Too old" refusals in a run that stalls: ~440 ->
//!   ~2300 (recorded 2078 and 2239).
//!
//! The study of what would shorten that stall ([`StartRamp`], and the IDR before the PLI
//! that item 51 put in the streamer, `proactive_idr`) is the example `first-overflow`, with its
//! table.
//!
//! The start (item 46), against the netem runs of 2026-12-17 (0dc4d80, C A E2 H I1 J G): the
//! first encode takes ~100 ms (recorded: the first IDR 107-109 ms after the join, the later
//! ones 6-30 ms), with nothing else encoded meanwhile; the browser drops an IDR slice that
//! comes before any SPS and PPS and asks for a keyframe (libwebrtc's H264SpsPpsTracker: one
//! PLI for the burst), and while it has shown no keyframe it asks again every 200 ms
//! (`max_wait_for_keyframe`) unless keyframe packets are arriving. With the start as at item
//! 45 (`Model::item_45_start`), seeds 1-10: the session drops until the next SPS at 0.94-1.06
//! s after waits of 426-481 ms in every scenario (recorded 1.0-1.1 s, 422-448 ms); on I1 the
//! reordering brings IDR slices before the SPS and PPS, the browser asks at 0.18-0.19 s and
//! the IDR comes 814-876 ms later, held by the 1 s between forced IDRs counted from the first
//! one (recorded 0.19 s, +844 ms, 4 PLIs, the first picture at ~1.35 s; here 1.22-1.29 s).
//! Not reproduced: G's 1.0 s freeze right after the drop (the browser received frames 16 to 23
//! and decoded none for ~0.73 s); here the drop costs a freeze of 0.2-0.4 s.
//!
//! What the encoder makes and the reports' phase (item 52, the default since): it fills ~0.9 of
//! the 4 Mbit/s target, not all of it; its IDRs are 78 KB up to 2.7 Mbit/s and 107 KB at 4, not
//! 87 at any; the sender reports have a phase of their own. The earlier numbers in this doc are
//! from before ([`Model::before_item_52`]). With it, item 45's start waits 412-464 ms (recorded
//! 422-448), and E2's first stall, with no IDR before the PLI, is 0, 1.0-1.5 or 3.5-4.5 s
//! (recorded 0, 1.0, 4.0 and 4.0). The reports: ticks without one 12-13% (recorded 7-18), samples
//! with a report and no RTT 6-7% (10-11 while only the last report counted; recorded then 4-14).
//!
//! Items 44's and 45's criteria (`rate-sim --criteria`), seeds 1-20 of A, E2, C, F, H, I1, I2, J
//! and E. What fails, and whose it is:
//! - H, 1% dropped: 3 of 20 (1.0-1.5%): the controller decreases 1.4 s after the first drop (a
//!   report every 0.5-1.5 s, a tick every 1 s; 1 of 20 without item 51's IDR). Its queue passes:
//!   at most 4 s over 80% per fall of the link's rate, which replaced 2% of the time from 20 s on
//!   (19 of 20 failed it): a rate that goes to the right target 1.0 s after the fall already gives
//!   1.8 s, 1.3 s after 2.2 (netem: 1.3 s after, ~3 s over 80%). Of 200 seeds 23 fail it, 5.2 s at
//!   most.
//! - A and E2 pass since the samples take every report of their interval and an unclean RTT holds
//!   the climb (`rate_adapt`'s doc): E2 seeds 1 and 10 dropped 1.97% at the first overflow, 0.46
//!   and 0.77 now; never received 0-0.53% (recorded 0-0.61). Of 200 seeds E2 3 and A 1 drop over
//!   1%.
//! - J, stalls over 7490a6f's + 1 s: seed 10 (2.0 s). The streamer's resend budget, neither the
//!   controller nor the model: the first IDR loses packets in a burst, and 15% of 1.5 Mbit/s with
//!   100 ms of depth resends two at a time.
//! - E, queue and drop: 20 of 20 (100%, 37%). The controller's floor: 1.5 Mbit/s through the
//!   pacer's 1.3 x is 2.0 on the wire. At a fixed 1.1 Mbit/s both pass, at 1.2 neither does.

use crate::proactive_idr::{self, ProactiveIdr, ReportTotals, Totals};
use crate::rate_adapt::{
    Action, Decision, FLOOR_1080P30_BPS, ProbeEvent, RateApplier, RateController, ReportPoint,
    Sample, Tuning,
};
use crate::resend_rules::{BUDGET_DEPTH, Budget, MAX_AGE, resend_interval};
use crate::send_pacer::{Pacing, TokenBucket, queue_limit};
use crate::wifi_session;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap, HashMap, VecDeque},
    time::{Duration, Instant},
};
use vaapi_encoder::{
    pacer::{FramePacer, KEEPALIVE},
    schedule::{IdrReason, IdrScheduler},
};

const MS: Duration = Duration::from_millis(1);

/// Item 48, evaluated here only (the streamer answers every NACK at once): when the NACK
/// responder answers a NACK.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResendHold {
    /// At once (the streamer)
    None,
    /// Only a sequence number the browser asks for again (libwebrtc asks again after its RTT)
    Repeat,
    /// At once if the packet left more than the RTT + this ago, else only when asked again
    Age(Duration),
    /// This much later, whatever happened meanwhile
    Delay(Duration),
}

/// Item 50's options A and B, evaluated here only: the first climb (up to the first decrease),
/// held back over a rate.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StartRamp {
    /// A: over this rate (bit/s) the climb is this share of the ceiling per second
    pub slow: Option<(f64, f64)>,
    /// B: the climb stops at `at_bps` until the reports say the link is clear there
    pub gate: Option<RampGate>,
}

/// Where the climb stops (option B), and until when: `reports` reports with an RTT in a row,
/// counted from when the target got there, each within `rise` of the lowest RTT so far. (A
/// report that echoes the same sender report as the one before has no RTT: not counted.)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RampGate {
    pub at_bps: f64,
    pub reports: u32,
    pub rise: Duration,
}

/// The world around the streamer's code.
#[derive(Debug, Clone, Copy)]
pub struct Model {
    /// How often the state is looked at
    pub step: Duration,
    /// Each way, besides the queue (netem `delay 50ms` on both sides)
    pub one_way: Duration,
    /// tbf `latency`: the buffer holds this long of the link rate...
    pub tbf_latency: Duration,
    /// ...plus its burst, bytes
    pub tbf_burst: usize,
    /// Bytes on the wire besides the RTP packet: SRTP tag 10, UDP 8, IPv4 20, Ethernet 14
    pub wire_overhead: usize,
    /// A sender report's bytes on the wire
    pub sr_bytes: usize,
    pub fps: u32,
    /// Screen pictures per second (KWin, moving page)
    pub screen_hz: u32,
    /// What the encoder produces at its QP ceiling (42) whatever the target, bit/s
    pub qp_ceiling_bps: f64,
    /// P frame size spread: ± this share, uniform
    pub p_spread: f64,
    pub idr_bytes: f64,
    pub idr_spread: f64,
    /// From the poll to the NALs published
    pub encode_time: Duration,
    /// A session counts in the backpressure from its start for this long without a receiver
    /// report (`pressure::JOIN_GRACE`, 5 s; zero: only once a report came, as before item 46)
    pub pressure_grace: Duration,
    /// The first IDR does not start the 1 s between forced ones
    /// (`IdrScheduler::with_first_idr_exempt`, as the streamer since item 46; false: before)
    pub first_idr_exempt: bool,
    /// A PLI this soon after the session started is held as a join's request (300 ms), not a
    /// PLI's (1 s); zero: never. An item 46 candidate, not in the streamer
    pub early_pli_as_join: Duration,
    /// No keyframe boost before the first RTT came. An item 46 candidate, not in the streamer
    pub no_boost_before_rtt: bool,
    /// When a NACK is answered: an item 48 evaluation, not in the streamer
    pub resend_hold: ResendHold,
    /// The same for the first frame (the netem runs of 2026-12-17: the first IDR 107-109 ms
    /// after the join request, every later one ~6-11 ms); the encoder takes nothing else
    /// meanwhile (the capture thread waits for it)
    pub first_encode_time: Duration,
    /// Periodic IDR (frames) and the least time between forced ones
    pub gop_frames: u32,
    pub min_forced_idr: Duration,
    /// NALs the session's channel holds
    pub channel_capacity: usize,
    /// The `--bitrate`
    pub ceiling_bps: u32,
    /// The receiver's NACK retry interval (libwebrtc's RTT without one) and retries (the
    /// recorded browser shows no limit up to ~34: item 50)
    pub nack_retry: Duration,
    pub nack_retries: u32,
    pub nack_process: Duration,
    /// No frame to show for this long: a PLI (again this long after it)
    pub pli_after: Duration,
    /// The same before the first keyframe was shown (libwebrtc's `max_wait_for_keyframe`)
    pub pli_after_no_keyframe: Duration,
    /// ...unless a keyframe packet came this recently
    pub keyframe_arriving: Duration,
    /// The receiver report interval, each one this share shorter or longer at most
    pub rr_interval: Duration,
    pub rr_spread: f64,
    /// The reports a session keeps for the controller's next sample (`feedback::EARLIER_REPORTS`
    /// and the last one)
    pub reports_kept: usize,
    /// The resend budget's depth (`resend_rules::BUDGET_DEPTH`)
    pub resend_depth: Duration,
    pub sr_interval: Duration,
    /// The controller's tick, and the first one after the viewer joined (if not
    /// `first_tick_anywhere`)
    pub tick: Duration,
    pub first_tick: Duration,
    /// The first tick anywhere in the first `tick` instead, by the seed
    pub first_tick_anywhere: bool,
    /// The sender reports start anywhere in their first interval, by the seed, instead of at the
    /// join (item 52; without it H's link drops at 30.0 s with a report just sent in every seed,
    /// and the next one that can show the queue leaves 1 s later)
    pub sender_reports_anywhere: bool,
    /// The share of the target the P frames fill, where that is over the QP ceiling's (item 52,
    /// from the netem runs of 2026-12-17: P frames of 14.4-14.8 KB at the 4 Mbit/s target in C, G
    /// and I1, 16.1 in H: 3.5-3.9 Mbit/s at 30 fps, not 4.0)
    pub target_filled: f64,
    /// The mean IDR at 2.5 Mbit/s and under, and at 4 Mbit/s, in between by the target (item 52,
    /// from the same runs: 78-79 KB up to 2.7 Mbit/s, 107 at 4; None: `idr_bytes` at any target)
    pub idr_bytes_by_target: Option<(f64, f64)>,
    /// Each tick this early or late at most, uniform (tokio's interval: 1 s on average, not
    /// between any two ticks)
    pub tick_jitter: Duration,
    /// The serve loop's wakeup for a change the applier held back: this late at most
    pub wake_lateness: Duration,
}

/// The reports a session keeps (`feedback::EARLIER_REPORTS` and the last one).
const REPORTS_KEPT: usize = 12;

impl Model {
    /// The streamer's side as before the first Wi-Fi session (9aa5527): 4 reports kept, 100 ms of
    /// resend budget at once (the controller's is `Tuning::before_wifi`).
    pub fn before_wifi(self) -> Self {
        Self {
            reports_kept: 4,
            resend_depth: 100 * MS,
            ..self
        }
    }

    /// A browser that sends its reports as the phone of 2026-12-23 did: one every 203 ms.
    pub fn five_reports_a_second(self) -> Self {
        Self {
            rr_interval: 203 * MS,
            rr_spread: 0.01,
            sr_interval: 1_015 * MS,
            ..self
        }
    }

    /// The streamer's start as at item 45 (0dc4d80): a session counts in the backpressure only
    /// once a receiver report came, and the first IDR starts the 1 s between forced ones. The
    /// world around it (the browser, the first encode) as now.
    pub fn item_45_start(self) -> Self {
        Self {
            pressure_grace: Duration::ZERO,
            first_idr_exempt: false,
            ..self
        }
    }

    /// The model of items 48 to 52, without item 52's corrections (the
    /// default now has them):
    /// the sender reports from the join on, P frames that fill the whole target, IDRs of 87 KB
    /// at any target.
    pub fn before_item_52(self) -> Self {
        Self {
            sender_reports_anywhere: false,
            target_filled: 1.0,
            idr_bytes_by_target: None,
            ..self
        }
    }
}

impl Default for Model {
    fn default() -> Self {
        Self {
            step: 10 * MS,
            one_way: 50 * MS,
            tbf_latency: 400 * MS,
            tbf_burst: 4_000,
            wire_overhead: 52,
            sr_bytes: 52 + 52,
            fps: 30,
            screen_hz: 60,
            qp_ceiling_bps: 3_400_000.0,
            p_spread: 0.2,
            idr_bytes: 87_000.0,
            idr_spread: 0.1,
            encode_time: 11 * MS,
            first_encode_time: 100 * MS,
            pressure_grace: Duration::from_secs(5),
            first_idr_exempt: true,
            early_pli_as_join: Duration::ZERO,
            no_boost_before_rtt: false,
            resend_hold: ResendHold::None,
            gop_frames: 120,
            min_forced_idr: Duration::from_secs(1),
            channel_capacity: 30,
            ceiling_bps: 4_000_000,
            nack_retry: 100 * MS,
            nack_retries: 100,
            nack_process: 20 * MS,
            pli_after: Duration::from_secs(3),
            pli_after_no_keyframe: 200 * MS,
            keyframe_arriving: 200 * MS,
            rr_interval: Duration::from_secs(1),
            rr_spread: 0.5,
            reports_kept: REPORTS_KEPT,
            resend_depth: BUDGET_DEPTH,
            sr_interval: Duration::from_secs(1),
            tick: Duration::from_secs(1),
            first_tick: 700 * MS,
            first_tick_anywhere: true,
            sender_reports_anywhere: true,
            target_filled: 0.9,
            idr_bytes_by_target: Some((78_500.0, 107_000.0)),
            tick_jitter: 20 * MS,
            wake_lateness: 2 * MS,
        }
    }
}

/// netem's loss on the way to the browser, before the queue.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Loss {
    None,
    /// `loss P`: each packet with this probability (0..1)
    Random(f64),
    /// `loss gemodel P R 1-H 1-K` (Gilbert-Elliott, sch_netem's `loss_gilb_ell`): in the good
    /// state a packet moves to the bad one with `p` and is lost with `good`; in the bad state
    /// it moves back with `r` and is lost with `bad`; the move is drawn first, the loss after,
    /// with the state the packet found
    Gilbert {
        p: f64,
        r: f64,
        bad: f64,
        good: f64,
    },
}

/// netem's delay on the way to the browser (50 ms each way in every scenario, see
/// [`Model::one_way`]), after the queue here: the link is 100 Mbit/s where these apply, so the
/// order of the two does not matter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Delay {
    /// `delay 50ms`
    Fixed,
    /// `delay 50ms J`: each packet 50 ms ± J, uniform (no distribution table); netem's queue
    /// sends by time, so packets reorder
    Jitter(Duration),
    /// `delay 50ms slot distribution normal MEAN SD`: each packet 50 ms, then out only when a
    /// slot opens, in order; a slot opens MEAN ± SD (normal) after the queue was last looked at
    /// with its head due past the slot before (sch_netem's `get_slot_next`), and lets every
    /// packet due out (no packet or byte limit)
    Slot { mean: Duration, sd: Duration },
}

/// A link and how long it runs.
#[derive(Debug, Clone)]
pub struct Scenario {
    pub name: &'static str,
    /// The link rate (bit/s) from each time on; the first at zero
    pub link: Vec<(Duration, u32)>,
    pub loss: Loss,
    pub delay: Delay,
    pub duration: Duration,
    /// With the Wi-Fi session's content, bursts and RTTs ([`Self::wifi`])
    pub wifi: bool,
    /// ...or the second one's ([`Self::wifi_2`])
    pub wifi_2: bool,
}

impl Scenario {
    fn fixed(name: &'static str, bps: u32, loss: f64) -> Self {
        Self {
            name,
            link: vec![(Duration::ZERO, bps)],
            loss: if loss > 0.0 {
                Loss::Random(loss)
            } else {
                Loss::None
            },
            delay: Delay::Fixed,
            duration: Duration::from_secs(60),
            wifi: false,
            wifi_2: false,
        }
    }

    /// No rate limit (100 Mbit/s here), `delay`, `loss`.
    fn unlimited(name: &'static str, delay: Delay, loss: Loss) -> Self {
        Self {
            delay,
            loss,
            ..Self::fixed(name, 100_000_000, 0.0)
        }
    }

    /// J with `bad` the loss in the bad state (the harness's line says 70%: ~2.3% of the
    /// packets in bursts of ~3).
    pub fn j(bad: f64) -> Self {
        Self::unlimited(
            "J",
            Delay::Fixed,
            Loss::Gilbert {
                p: 0.01,
                r: 0.3,
                bad,
                good: 0.001,
            },
        )
    }

    /// The netem scenarios: A (3 Mbit/s, 1% loss), E2 (2.5), C (100), F (6), H (6, 2.5 from
    /// 30 s, 6 from 60 s, 120 s in all: 60 s to recover), E (1.5); with no rate limit, I1
    /// (delay 50 ms ± 20 ms, reordering), I2 (slots 20 ms ± 10 ms apart, in order), J (gemodel
    /// 1% 30% 70% 0.1%), G (1% loss).
    pub fn all() -> Vec<Scenario> {
        vec![
            Self::fixed("A", 3_000_000, 0.01),
            Self::fixed("E2", 2_500_000, 0.0),
            Self::fixed("C", 100_000_000, 0.0),
            Self::fixed("F", 6_000_000, 0.0),
            Scenario {
                name: "H",
                link: vec![
                    (Duration::ZERO, 6_000_000),
                    (Duration::from_secs(30), 2_500_000),
                    (Duration::from_secs(60), 6_000_000),
                ],
                loss: Loss::None,
                delay: Delay::Fixed,
                duration: Duration::from_secs(120),
                wifi: false,
                wifi_2: false,
            },
            Self::fixed("E", 1_500_000, 0.0),
            Self::unlimited("I1", Delay::Jitter(20 * MS), Loss::None),
            Self::unlimited(
                "I2",
                Delay::Slot {
                    mean: 20 * MS,
                    sd: 10 * MS,
                },
                Loss::None,
            ),
            Self::j(0.7),
            Self::unlimited("G", Delay::Fixed, Loss::Random(0.01)),
        ]
    }

    /// W: the first Wi-Fi session with a phone (`wifi_session`), on a link with room (50 Mbit/s)
    /// and 2 ms each way: the content's rate, a burst of consecutive packets lost where packets
    /// were NACKed, and each RTT late by a recorded rise (the report that brings it, on its way
    /// back; whether the video waited too is not known). The session's values in blocks of 10 s, or
    /// 10 RTTs, from random places. Nothing here has a queue: every decrease for the RTT is for
    /// nothing. Not in [`Self::all`]: the items' criteria are about the netem links.
    pub fn wifi() -> Self {
        Self {
            duration: Duration::from_secs(206),
            wifi: true,
            ..Self::fixed("W", 50_000_000, 0.0)
        }
    }

    /// W2: the second session, as W but with the bursts and the RTTs where they were in it, in
    /// blocks of 30 s: unlike W's, a high RTT there often follows another (27% against 7). It
    /// checks what was chosen on W: no threshold comes from it.
    pub fn wifi_2() -> Self {
        Self {
            name: "W2",
            duration: Duration::from_secs(240),
            wifi_2: true,
            ..Self::wifi()
        }
    }

    /// The model this scenario runs with.
    fn adapt(&self, model: &Model) -> Model {
        if !self.wifi {
            return *model;
        }
        Model {
            one_way: 2 * MS,
            // The content's rate is recorded against the target: nothing else sets it
            qp_ceiling_bps: 0.0,
            target_filled: 1.0,
            ..*model
        }
    }

    pub fn by_name(name: &str) -> Option<Scenario> {
        Self::all().into_iter().find(|s| s.name == name)
    }

    /// Whether the link keeps one rate the whole run.
    pub fn is_fixed(&self) -> bool {
        self.link.len() == 1
    }
}

/// One tick of the controller under test, as the simulator sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct TickOutcome {
    /// The rate applied to the encoder after the tick
    pub applied_bps: u32,
    /// The rate the applier changed to at this tick
    pub change: Option<u32>,
    pub decreased: bool,
    /// The decrease's signal, by kind (nacks, rtt, rtt-step, jitter, report-loss, silent)
    pub signal: Option<&'static str>,
    /// A probe (item 44): "start", "pass", "fail"
    pub probe: Option<&'static str>,
    /// What the controller did, as its log would say (the decrease's signal, the hold reason)
    pub note: String,
}

/// The stall time (stalls of 1 s or more) of the controller of 7490a6f, the one the netem
/// runs of 2026-12-15 recorded, seeds 1-20: item 44's criterion is this build's stalls at most
/// these + 1 s. That controller left in item 49; these were recorded again with the source
/// of c85e609, the last with it, and the corrections of the model of items 50 and 52 put into it
/// (as it was, it gives the table recorded at item 49 to the digit). They go with that model: a
/// later model change leaves them as they were.
pub const RECORDED_7490A6F_STALLS: [(&str, [f64; 20]); 9] = [
    (
        "A",
        [
            18.0, 21.0, 15.5, 20.5, 19.0, 21.0, 24.5, 20.0, 20.0, 19.5, 19.0, 19.0, 16.0, 16.0,
            19.0, 16.0, 23.0, 17.0, 17.0, 22.0,
        ],
    ),
    (
        "E2",
        [
            27.0, 27.0, 29.0, 30.0, 28.5, 29.5, 27.0, 30.5, 28.0, 28.0, 22.0, 20.0, 25.5, 27.5,
            29.5, 29.0, 26.0, 24.5, 25.0, 27.5,
        ],
    ),
    ("C", [0.0; 20]),
    ("F", [0.0; 20]),
    (
        "H",
        [
            15.5, 22.0, 21.5, 19.5, 19.5, 22.0, 22.0, 22.0, 19.5, 22.5, 16.5, 19.0, 22.0, 19.0,
            16.0, 15.5, 23.0, 20.5, 23.0, 22.0,
        ],
    ),
    (
        "I1",
        [
            1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0,
            1.0, 1.0, 1.0,
        ],
    ),
    ("I2", [0.0; 20]),
    (
        "J",
        [
            0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 1.0, 1.0,
            0.0, 0.0, 0.0,
        ],
    ),
    (
        "E",
        [
            60.0, 60.0, 60.0, 60.0, 59.5, 60.0, 60.0, 60.0, 60.0, 60.0, 59.5, 60.0, 60.0, 60.0,
            59.5, 60.0, 59.5, 60.0, 60.0, 60.0,
        ],
    ),
];

/// [`RECORDED_7490A6F_STALLS`] for a scenario and seed (1-20), if recorded.
pub fn recorded_7490a6f_stall(scenario: &str, seed: u64) -> Option<Duration> {
    let (_, stalls) = RECORDED_7490A6F_STALLS
        .iter()
        .find(|(name, _)| *name == scenario)?;
    let index = usize::try_from(seed.checked_sub(1)?).ok()?;
    stalls.get(index).map(|&s| Duration::from_secs_f64(s))
}

/// The controller and its applier, as the serve loop drives them.
pub trait Control {
    /// The rate the encoder opens with.
    fn start_bps(&self) -> u32;
    fn observe(&mut self, viewer: u32, sample: Sample);
    fn encoder_skipped(&mut self);
    fn tick(&mut self, now: Duration) -> TickOutcome;
    /// When a change the applier held back may go (`RateApplier::due_at`).
    fn due_at(&self) -> Option<Duration> {
        None
    }
    /// The change held back, at its wakeup.
    fn retry(&mut self, _now: Duration) -> Option<u32> {
        None
    }
    /// Whether keyframes pass at the pacer's boost now.
    fn keyframe_boost(&self) -> bool {
        true
    }
    /// The rule for an IDR before the browser's PLI (`Tuning::proactive_idr`).
    fn proactive_idr(&self) -> Option<proactive_idr::Rule> {
        None
    }
}

/// The controller of this build (`rate_adapt`) with its applier.
pub struct Current {
    controller: RateController,
    applier: RateApplier,
    applied: u32,
    ramp: Option<Ramp>,
    proactive_idr: Option<proactive_idr::Rule>,
}

/// [`StartRamp`] under way (gone at the first decrease).
struct Ramp {
    limits: StartRamp,
    /// What the controller climbs per second at the start, bit/s, and the ceiling
    climb_bps: f64,
    ceiling_bps: f64,
    last_tick: Option<Duration>,
    /// The lowest RTT, the clear reports in a row at the gate (None: not there yet), and
    /// whether the gate opened
    rtt_base: Option<Duration>,
    clear: Option<u32>,
    open: bool,
}

impl Ramp {
    fn observe(&mut self, sample: &Sample) {
        let (Some(gate), Some(rtt)) = (self.limits.gate, sample.rtt) else {
            return;
        };
        let base = self.rtt_base.map_or(rtt, |b| b.min(rtt));
        self.rtt_base = Some(base);
        if let Some(clear) = self.clear.as_mut() {
            *clear = if rtt <= base + gate.rise {
                *clear + 1
            } else {
                0
            };
            self.open |= *clear >= gate.reports;
        }
    }

    /// Where the climb from `from` may get in `elapsed` seconds, at most.
    fn limit(&self, from: f64, elapsed: f64) -> f64 {
        let mut to = from + self.climb_bps * elapsed;
        if let Some((above, per_second)) = self.limits.slow
            && to > above
        {
            let start = from.max(above);
            let left = elapsed - (start - from) / self.climb_bps;
            to = start + self.ceiling_bps * per_second * left;
        }
        match self.limits.gate {
            Some(gate) if !self.open => to.min(gate.at_bps.max(from)),
            _ => to,
        }
    }
}

/// The viewer that stands in front of the real one to hold a climb ([`Current::ramp_tick`]).
const HOLDING_VIEWER: u32 = u32::MAX;

impl Current {
    pub fn new(ceiling_bps: u32, tuning: Tuning) -> Self {
        let controller = RateController::new(FLOOR_1080P30_BPS, ceiling_bps, tuning);
        let applied = controller.target_bps();
        Self {
            controller,
            applier: RateApplier::new(applied),
            applied,
            ramp: None,
            proactive_idr: tuning.proactive_idr,
        }
    }

    /// The same, starting at `bps` instead of the floor.
    pub fn starting_at(self, bps: u32) -> Self {
        let controller = self.controller.starting_at(bps);
        let applied = controller.target_bps();
        Self {
            controller,
            applier: RateApplier::new(applied),
            applied,
            ..self
        }
    }

    /// The same with the first climb held back (item 50's options A and B).
    pub fn with_start_ramp(ceiling_bps: u32, tuning: Tuning, limits: StartRamp) -> Self {
        let ceiling = f64::from(ceiling_bps);
        Self {
            ramp: (limits != StartRamp::default()).then_some(Ramp {
                limits,
                climb_bps: ceiling * tuning.first_increase_per_second,
                ceiling_bps: ceiling,
                last_tick: None,
                rtt_base: None,
                clear: None,
                open: false,
            }),
            ..Self::new(ceiling_bps, tuning)
        }
    }

    /// The controller's tick; during the first climb, no further than the ramp allows.
    ///
    /// The controller itself has no such limit and is not changed for this study: a copy ticks
    /// first, and if it climbs too far the real one is given a tick it must hold (another viewer
    /// with no RTT yet, gone right after) just long enough before this one, as a climb is as
    /// long as the time since the last tick. Everything else it keeps is as in any run.
    fn controller_tick(&mut self, now: Duration) -> Decision {
        let Some(ramp) = self.ramp.as_mut() else {
            return self.controller.tick(now);
        };
        let elapsed = ramp
            .last_tick
            .map_or(Duration::ZERO, |last| now.saturating_sub(last))
            .min(Duration::from_secs(1));
        ramp.last_tick = Some(now);
        let from = f64::from(self.controller.target_bps());
        let mut free = self.controller.clone();
        let decision = free.tick(now);
        match decision.action {
            Action::Increase => {}
            _ => {
                if matches!(decision.action, Action::Decrease { .. }) {
                    self.ramp = None;
                }
                self.controller = free;
                return decision;
            }
        }
        let to = ramp.limit(from, elapsed.as_secs_f64());
        if let Some(gate) = ramp.limits.gate
            && to >= gate.at_bps - 1.0
        {
            ramp.clear.get_or_insert(0);
        }
        // (the targets are whole bit/s)
        if to + 1.0 >= f64::from(decision.target_bps) {
            self.controller = free;
            return decision;
        }
        let climb = Duration::from_secs_f64((to - from) / ramp.climb_bps).min(elapsed);
        let hold_at = now - climb;
        self.controller.observe(
            HOLDING_VIEWER,
            Sample {
                at: hold_at,
                ..Sample::default()
            },
        );
        let held = self.controller.tick(hold_at);
        self.controller.forget(HOLDING_VIEWER);
        debug_assert!((f64::from(held.target_bps) - from).abs() < 2.0);
        if climb.is_zero() {
            held
        } else {
            self.controller.tick(now)
        }
    }
}

impl Control for Current {
    fn start_bps(&self) -> u32 {
        self.controller.target_bps()
    }

    fn observe(&mut self, viewer: u32, sample: Sample) {
        if let Some(ramp) = self.ramp.as_mut() {
            ramp.observe(&sample);
        }
        self.controller.observe(viewer, sample);
    }

    fn encoder_skipped(&mut self) {
        self.controller.encoder_skipped();
    }

    fn tick(&mut self, now: Duration) -> TickOutcome {
        let decision = self.controller_tick(now);
        let change = self.applier.update(now, &decision).map(|c| c.to_bps);
        if let Some(bps) = change {
            self.applied = bps;
        }
        TickOutcome {
            applied_bps: self.applied,
            change,
            decreased: matches!(decision.action, Action::Decrease { .. }),
            signal: match decision.action {
                Action::Decrease { signal, .. } => Some(match signal {
                    crate::rate_adapt::Signal::Nacks(_) => "nacks",
                    crate::rate_adapt::Signal::Rtt { .. } => "rtt",
                    crate::rate_adapt::Signal::RttStep { .. } => "rtt-step",
                    crate::rate_adapt::Signal::Jitter { .. } => "jitter",
                    crate::rate_adapt::Signal::ReportLoss(_) => "report-loss",
                    crate::rate_adapt::Signal::Silent(_) => "silent",
                }),
                _ => None,
            },
            probe: decision.probe.and_then(|p| match p {
                ProbeEvent::Started { .. } => Some("start"),
                ProbeEvent::Passed { .. } => Some("pass"),
                ProbeEvent::Failed { .. } => Some("fail"),
                ProbeEvent::PutOff { .. } => None,
            }),
            note: match decision.probe {
                Some(p) => format!("probe: {p:?}"),
                None => note(&decision.action, decision.hold.map(|h| h.to_string())),
            },
        }
    }

    fn due_at(&self) -> Option<Duration> {
        self.applier.due_at()
    }

    fn retry(&mut self, now: Duration) -> Option<u32> {
        let change = self.applier.retry(now).map(|c| c.to_bps);
        if let Some(bps) = change {
            self.applied = bps;
        }
        change
    }

    fn keyframe_boost(&self) -> bool {
        self.controller.keyframe_boost()
    }

    fn proactive_idr(&self) -> Option<proactive_idr::Rule> {
        self.proactive_idr
    }
}

/// A decision as the log says it.
fn note(action: &Action, hold: Option<String>) -> String {
    match action {
        Action::Decrease { signal, .. } => format!("decrease: {signal}"),
        Action::Undone(_) => "decrease undone".to_owned(),
        Action::Increase => "increase".to_owned(),
        _ => hold.unwrap_or_default(),
    }
}

/// xorshift64*: small, fixed, the same on every build.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in [1 - spread, 1 + spread].
    fn around_one(&mut self, spread: f64) -> f64 {
        1.0 + spread * (2.0 * self.unit() - 1.0)
    }

    /// Standard normal (Box-Muller).
    fn normal(&mut self) -> f64 {
        let u = 1.0 - self.unit();
        let v = self.unit();
        (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
    }
}

/// One packet through sch_netem's `loss_gilb_ell`: the move between the states first, then
/// the loss, with the state the packet found. `(p, r, bad, good)` as in [`Loss::Gilbert`].
fn gilbert_elliott(
    bad_state: &mut bool,
    rng: &mut Rng,
    (p, r, bad, good): (f64, f64, f64, f64),
) -> bool {
    let was_bad = *bad_state;
    if rng.unit() < if was_bad { r } else { p } {
        *bad_state = !was_bad;
    }
    rng.unit() < if was_bad { bad } else { good }
}

/// The largest RTP payload (`rtp::RTP_MTU` 1200 less the 12-byte header).
const MAX_PAYLOAD: usize = 1188;
/// The RTP header, counted with the payload by the pacer and the NACK responder.
const RTP_HEADER: usize = 12;
/// A NACKed sequence number counts once per this long (`feedback::UNIQUE_NACK_WINDOW`).
const UNIQUE_NACK_WINDOW: Duration = Duration::from_secs(1);
/// A session counts in the backpressure until this long after its latest receiver report
/// (`pressure::HEALTH_WINDOW`).
const HEALTH_WINDOW: Duration = Duration::from_secs(3);
/// A falling-behind session asks for a keyframe at most once per this long
/// (`video::LAG_REQUEST_INTERVAL`).
const LAG_REQUEST_INTERVAL: Duration = Duration::from_secs(1);

/// RTP payload sizes of a NAL of `bytes`: one packet if it fits, else FU-A fragments, each with
/// the 2-byte FU header and up to 1186 bytes of the NAL past its header byte.
fn payload_sizes(bytes: usize) -> Vec<usize> {
    if bytes <= MAX_PAYLOAD {
        return vec![bytes];
    }
    let body = bytes - 1;
    let per = MAX_PAYLOAD - 2;
    (0..body.div_ceil(per))
        .map(|i| 2 + per.min(body - i * per))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NalKind {
    /// The STAP-A with the SPS and the PPS
    Sps,
    Idr,
    P,
}

impl NalKind {
    fn keyframe(self) -> bool {
        self != NalKind::P
    }
}

/// One NAL as the encoder publishes it.
#[derive(Debug, Clone, Copy)]
struct Nal {
    kind: NalKind,
    bytes: usize,
    /// Its access unit (the encoder's frame number), the unit's pts and packets in all
    unit: u64,
    pts: Duration,
    unit_packets: u32,
    published: Duration,
}

#[derive(Debug, Clone, Copy)]
struct Rtp {
    seq: u64,
    payload: usize,
    unit: u64,
    unit_packets: u32,
    pts: Duration,
    keyframe: bool,
    /// The first packet of a keyframe's unit (the SPS)
    starts_keyframe: bool,
    /// The NAL it carries (a part of)
    nal: NalKind,
    resend: bool,
    /// When the original left the streamer
    first_sent: Duration,
}

#[derive(Debug, Clone, Copy)]
enum Packet {
    Rtp(Rtp),
    /// A sender report, by its number
    Sr(usize),
}

impl Packet {
    fn wire_bytes(&self, model: &Model) -> usize {
        match self {
            Packet::Rtp(r) => r.payload + RTP_HEADER + model.wire_overhead,
            Packet::Sr(_) => model.sr_bytes,
        }
    }
}

/// A receiver report's block.
#[derive(Debug, Clone, Copy)]
struct Report {
    fraction_lost: f64,
    jitter: Duration,
    /// The highest sequence number received and the packets lost in all
    highest: u64,
    total_lost: i64,
    /// The last sender report received (its number) and the time since
    sr: Option<(usize, Duration)>,
}

#[derive(Debug, Clone)]
enum Feedback {
    Nack(Vec<u64>),
    Pli,
    Report(Report),
}

#[derive(Debug, Clone)]
enum Ev {
    /// A new screen picture (KWin, 60 Hz)
    Screen,
    /// The encoder pacer's wakeup, if still the one set
    Wake(Duration),
    /// An encoded access unit's NALs reach the session's channel
    Publish(Vec<Nal>),
    /// The session wrote its NAL's last packet
    SessionFree,
    /// A packet leaves the streamer for the link
    Wire(Packet),
    /// The bottleneck's head packet is out (if the generation still holds)
    LinkOut(u64),
    /// A packet reaches the browser
    Arrive(Packet),
    /// RTCP reaches the streamer
    Feedback(Feedback),
    /// netem's watchdog for its slot queue (if the generation still holds)
    SlotWatchdog(u64),
    ReceiverReport,
    SenderReport,
    NackProcess,
    /// A NACK's answer held back (`ResendHold::Delay`)
    HeldNack(u64),
    Measure,
    Tick,
    /// The serve loop's wakeup for a change the applier held back, if still the one set
    ApplierWake(Duration),
    LinkRate(u32),
}

struct Queued {
    at: Duration,
    n: u64,
    ev: Ev,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.n) == (other.at, other.n)
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Queued {
    // The earliest first (BinaryHeap is a max-heap), then in the order they were queued
    fn cmp(&self, other: &Self) -> Ordering {
        (other.at, other.n).cmp(&(self.at, self.n))
    }
}

/// The session's counters (`feedback::LinkCounters`, what the samples are made of).
#[derive(Debug, Clone, Copy, Default)]
struct Counters {
    packets_sent: u64,
    bytes_sent: u64,
    keyframes_sent: u64,
    keyframe_bytes_sent: u64,
    packets_asked_unique: u64,
    reports: u64,
    /// The latest report: when it came, its highest sequence number and loss in all
    report_at: Option<Duration>,
    highest: u64,
    total_lost: i64,
    /// Resends refused as too old so far when it came, and PLIs received
    too_old_at_report: u64,
    keyframe_requests: u64,
    /// The latest reports, the newest first (`feedback::LinkCounters`)
    recent: [Option<ReportPoint>; REPORTS_KEPT],
}

/// `feedback::sample_between`.
fn sample_between(previous: &Counters, now: &Counters, at: Duration) -> Sample {
    let count = now.reports - previous.reports;
    let recent = now.recent.into_iter().flatten();
    let mut reports: Vec<ReportPoint> = recent.take(count as usize).collect();
    reports.reverse();
    Sample {
        at,
        packets_sent: now.packets_sent - previous.packets_sent,
        bytes_sent: now.bytes_sent - previous.bytes_sent,
        packets_asked: now.packets_asked_unique - previous.packets_asked_unique,
        keyframe: now.keyframes_sent != previous.keyframes_sent,
        keyframe_bytes: now.keyframe_bytes_sent - previous.keyframe_bytes_sent,
        ..Sample::default()
    }
    .with_reports(previous.recent[0], &reports, count as u32)
}

/// A packet the NACK responder holds.
#[derive(Debug, Clone, Copy)]
struct Held {
    rtp: Rtp,
    at: Duration,
    bytes: usize,
    last_resent: Option<Duration>,
}

/// One NACK entry of the browser's list (libwebrtc's `NackRequester::NackInfo`).
#[derive(Debug, Clone, Copy)]
struct NackEntry {
    sent_at: Option<Duration>,
    retries: u32,
}

/// An access unit the browser is assembling.
#[derive(Debug, Clone, Copy)]
struct Unit {
    total: u32,
    got: u32,
    keyframe: bool,
    max_seq: u64,
}

/// What a second looked like (at each controller tick).
#[derive(Debug, Clone, PartialEq)]
pub struct Second {
    pub at: Duration,
    /// The rate applied to the encoder after the tick
    pub target_bps: u32,
    /// The RTT of the report the tick saw, if a new one came
    pub rtt: Option<Duration>,
    /// RTP bytes the session sent (resends included) and the browser got, over the second
    pub sent_bps: f64,
    pub delivered_bps: f64,
    /// The same, each packet once (no duplicate resends)
    pub goodput_bps: f64,
    /// The fullest the bottleneck's buffer was (share of its limit)
    pub queue_max: f64,
    /// Frames the browser showed
    pub decoded: u32,
    /// Frames the encoder made, and skipped for the queues
    pub encoded: u32,
    pub skipped: u64,
    pub decreased: bool,
    /// The decrease's signal, by kind ([`TickOutcome::signal`])
    pub signal: Option<&'static str>,
    /// A probe event ([`TickOutcome::probe`])
    pub probe: Option<&'static str>,
    /// The sample the controller got: packets sent, NACKed (each once a second), a new report
    pub packets_sent: u64,
    pub packets_asked: u64,
    pub new_report: bool,
    pub note: String,
}

/// A proactive IDR asked for, and what the browser (which the streamer does not see) was at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProactiveAsked {
    pub at: Duration,
    pub trigger: proactive_idr::Trigger,
    /// The packets the browser still lacked and needed (after the last frame it showed): none,
    /// and the IDR was for nothing
    pub missing: usize,
    /// Since the last frame it showed
    pub frozen: Duration,
    /// When the IDR was shown (filled in at the end; None: lost on the way, or the run ended)
    pub shown: Option<Duration>,
}

/// What a run measured.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub scenario: &'static str,
    pub duration: Duration,
    /// The link rate from each time on (the scenario's)
    pub link: Vec<(Duration, u32)>,
    pub seconds: Vec<Second>,
    /// The applier's changes: when, from, to
    pub changes: Vec<(Duration, u32, u32)>,
    /// Time the bottleneck's buffer was over 80% full, in all and from 20 s on
    pub queue_over_80: Duration,
    pub queue_over_80_after_20: Duration,
    /// The same at each rate of [`Self::link`]
    pub queue_over_80_by_link: Vec<Duration>,
    /// Bytes put on the link (resends and sender reports included), dropped by the full
    /// buffer, lost at random; from 20 s on too
    pub sent_bytes: u64,
    pub dropped_bytes: u64,
    pub sent_bytes_after_20: u64,
    pub dropped_bytes_after_20: u64,
    pub lost_bytes: u64,
    /// When the buffer dropped a packet
    pub drops: Vec<Duration>,
    pub plis: u32,
    pub idrs: u32,
    /// IDRs the full buffer dropped packets of, and IDRs the browser showed
    pub idrs_hit: u32,
    pub idrs_shown: u32,
    /// Each IDR: when it was encoded, whether the full buffer dropped packets of it
    pub idr_log: Vec<(Duration, bool)>,
    /// The same IDRs: when the browser showed each (None: never)
    pub idr_shown_at: Vec<Option<Duration>>,
    /// When the browser asked for a keyframe, and the IDRs asked for before it did
    pub pli_log: Vec<Duration>,
    pub proactive_idrs: Vec<ProactiveAsked>,
    /// The highest loss a receiver report said (0..1)
    pub report_loss_max: f64,
    pub frames_decoded: u32,
    /// (sample time, frames decoded so far) every 0.5 s, as the harness samples the browser
    pub decoded_windows: Vec<(Duration, u32)>,
    /// Every report's RTT, when it came
    pub rtts: Vec<(Duration, Duration)>,
    pub resends: u64,
    /// NACKed sequence numbers in all, and once per second (the controller's count)
    pub asked: u64,
    pub asked_unique: u64,
    /// Not resent: too old (or not held), before the keyframe, too soon, over budget
    pub denied: [u64; 4],
    /// Packets sent (new), and those the browser never got
    pub packets_sent: u64,
    pub packets_never_received: u64,
    /// Bytes resent (RTP), and those of packets whose original reached the browser anyway
    /// (reordered, not lost: the resend was of no use)
    pub resent_bytes: u64,
    pub useless_resent_bytes: u64,
    /// The session dropping frames until the next SPS (`video::forward_frames_paced`): when,
    /// and how long the NAL had waited (zero: the channel overflowed)
    pub fell_behind: Vec<(Duration, Duration)>,
    /// When the browser first showed a picture
    pub first_picture: Option<Duration>,
    /// The longest time between two pictures shown, the first after the first picture and
    /// before 3 s
    pub startup_freeze: Duration,
    /// Each requested IDR: when the first request it served came, when it was encoded
    pub idr_waits: Vec<(Duration, Duration)>,
    /// When the browser dropped a packet of an IDR for want of an SPS and a PPS (and asked
    /// for a keyframe)
    pub idr_packets_without_sps: Vec<Duration>,
    /// Packets whose original never arrived and a resend did: from the original leaving to the
    /// resend arriving
    pub repairs: Vec<Duration>,
    /// NACKs not answered, waiting for the browser to ask again (`ResendHold`)
    pub held_for_a_repeat: u64,
}

/// Where scenario W is in the recorded session.
struct Wifi {
    second_session: bool,
    /// The recorded second each second of the run takes, and the recorded RTT each new one does
    seconds: Vec<usize>,
    rtts: Vec<usize>,
    next_rtt: usize,
    /// The sender report last echoed, and when the last report arrives (they stay in order)
    last_sr: Option<usize>,
    back_at: Duration,
    /// The second a burst is in, and its packets still to lose
    burst: (usize, u32),
}

impl Wifi {
    /// The recorded values in blocks of 10 from random places, enough for `duration`.
    fn new(duration: Duration, seed: u64, second_session: bool) -> Self {
        let block: usize = if second_session { 30 } else { 10 };
        let mut rng = Rng::new(seed ^ 0x31F1);
        let mut blocks = |len: usize| -> Vec<usize> {
            (0..=duration.as_secs() as usize / block)
                .flat_map(|_| {
                    let from = (rng.unit() * (len + 1 - block) as f64) as usize;
                    from..from + block
                })
                .collect()
        };
        Self {
            second_session,
            seconds: blocks(if second_session {
                wifi_session::SECONDS_2.len()
            } else {
                wifi_session::SECONDS.len()
            }),
            rtts: blocks(wifi_session::RTT_RISES.len()),
            next_rtt: 0,
            last_sr: None,
            back_at: Duration::ZERO,
            burst: (0, 0),
        }
    }

    /// The recorded second at `t`: the content's rate, the packets lost, whether an RTT was seen.
    fn second(&self, t: Duration) -> (f64, u32, bool) {
        let i = self.seconds.get(t.as_secs() as usize);
        i.map_or((1.0, 0, true), |&i| {
            if self.second_session {
                let (rate, asked, _) = wifi_session::SECONDS_2[i];
                (rate, asked, true)
            } else {
                wifi_session::SECONDS[i]
            }
        })
    }

    /// The P frames' rate at `t`: a share of `target`, or what the content needs.
    fn rate(&self, t: Duration, target: f64, ceiling: f64) -> f64 {
        let share = self.second(t).0;
        let limited = self.second_session
            && (self.seconds.get(t.as_secs() as usize))
                .is_some_and(|i| wifi_session::LIMITED_2.contains(i));
        if limited {
            (ceiling * share).min(target)
        } else {
            target * share
        }
    }

    /// How late the next new RTT's report is, at `t`, ms.
    fn rise(&mut self, t: Duration) -> u32 {
        if self.second_session {
            let i = self.seconds.get(t.as_secs() as usize);
            return i.map_or(0, |&i| wifi_session::SECONDS_2[i].2);
        }
        let i = self.rtts[self.next_rtt % self.rtts.len()];
        self.next_rtt += 1;
        wifi_session::RTT_RISES[i]
    }

    /// Whether the packet leaving at `t` is lost: the second's burst starts 300 ms into it.
    fn loses(&mut self, t: Duration) -> bool {
        let second = t.as_secs() as usize;
        if t.subsec_millis() < 300 {
            return false;
        }
        if self.burst.0 != second {
            self.burst = (second, self.second(t).1);
        }
        let lost = self.burst.1 > 0;
        self.burst.1 = self.burst.1.saturating_sub(1);
        lost
    }

    /// When a report due at `at` arrives: the first to echo a sender report late by an RTT's rise.
    fn report_arrives(&mut self, at: Duration, sr: Option<usize>) -> Duration {
        let mut at = at;
        if sr.is_some() && sr != self.last_sr {
            self.last_sr = sr;
            at += MS * self.rise(at);
        }
        self.back_at = self.back_at.max(at);
        self.back_at
    }
}

/// The run: the streamer's parts, the link and the browser, on one event queue.
struct Sim<'a> {
    model: Model,
    wifi: Option<Wifi>,
    control: &'a mut dyn Control,
    pacer_factor: f64,
    base: Instant,
    now: Duration,
    events: BinaryHeap<Queued>,
    n: u64,
    rng_loss: Rng,
    rng_size: Rng,
    rng_rtcp: Rng,
    rng_tick: Rng,
    rng_sr: Rng,
    /// Ticks so far, the last one's time, the applier's wakeup set
    ticks: u32,
    last_tick: Duration,
    applier_wake: Option<Duration>,

    // The encoder
    pacer: FramePacer,
    wake_at: Option<Duration>,
    next_screen: u64,
    target_bps: u32,
    next_unit: u64,
    encoded_second: u32,

    // The session
    pacing: Pacing,
    pacing_version: u64,
    keyframe_boost: bool,
    bucket: TokenBucket,
    bucket_version: u64,
    channel: VecDeque<Nal>,
    lagged: bool,
    gate_open: bool,
    lag_pending: bool,
    lag_last: Option<Duration>,
    keyframe_bytes: Option<usize>,
    last_keyframe_bytes: usize,
    busy: bool,
    current_published: Duration,
    next_seq: u64,
    counters: Counters,
    previous: Option<Counters>,
    last_skipped: u64,
    unique: HashMap<u64, Duration>,
    last_report_at: Option<Duration>,

    // The NACK responder
    held: HashMap<u64, Held>,
    held_order: VecDeque<u64>,
    newest_sent: Option<u64>,
    keyframe_start: Option<u64>,
    budget: Budget,

    // RTCP
    sr_sent: Vec<Duration>,
    /// The sender report the last receiver report echoed
    last_echoed: Option<usize>,

    // The link
    link_bps: u32,
    loss: Loss,
    /// Gilbert-Elliott's state: bad
    loss_bad: bool,
    delay: Delay,
    rng_net: Rng,
    /// netem's slot queue (when due, the packet), when its slot opens, its watchdog
    slot_queue: VecDeque<(Duration, Packet)>,
    slot_next: Duration,
    slot_watchdog: u64,
    queue: VecDeque<Packet>,
    backlog: usize,
    generation: u64,

    /// IDR units that lost a packet in the buffer
    idr_units_hit: std::collections::HashSet<u64>,
    /// The IDRs' units, as `Outcome::idr_log`
    idr_units: Vec<u64>,

    proactive: ProactiveIdr,

    /// Each resent packet: how many times, its bytes; packets whose original arrived
    resent: HashMap<u64, (u64, u64)>,
    /// Sequence numbers NACKed at least once (`ResendHold`)
    nacked_once: std::collections::HashSet<u64>,
    originals_arrived: std::collections::HashSet<u64>,

    /// The first IDR request not served yet
    idr_requested: Option<Duration>,
    /// The encoder is inside an encode until then
    encoder_busy_until: Option<Duration>,
    /// A report with an RTT reached the streamer
    rtt_seen: bool,

    // The browser
    newest: Option<u64>,
    /// The SPS and PPS came (libwebrtc's `H264SpsPpsTracker` keeps them by id)
    seen_sps: bool,
    received: std::collections::HashSet<u64>,
    nacks: BTreeMap<u64, NackEntry>,
    cumulative_loss: i64,
    report_loss_mark: i64,
    report_newest_mark: Option<u64>,
    jitter: f64,
    last_transit: Option<f64>,
    last_pts: Option<Duration>,
    last_sr: Option<(usize, Duration)>,
    units: BTreeMap<u64, Unit>,
    next_decode: Option<u64>,
    last_decoded: Option<Duration>,
    last_pli: Option<Duration>,
    last_keyframe_packet: Option<Duration>,

    out: Outcome,
    // This second's
    sec_sent: u64,
    sec_delivered: u64,
    sec_goodput: u64,
    sec_queue_max: f64,
    sec_decoded: u32,
}

/// Runs `scenario` with `control` deciding the rate.
pub fn run(
    scenario: &Scenario,
    control: &mut dyn Control,
    model: &Model,
    pacer_factor: f64,
    seed: u64,
) -> Outcome {
    let mut sim = Sim::new(
        scenario,
        control,
        &scenario.adapt(model),
        pacer_factor,
        seed,
    );
    sim.start(scenario);
    sim.run_until(scenario.duration);
    sim.finish()
}

impl<'a> Sim<'a> {
    fn new(
        scenario: &Scenario,
        control: &'a mut dyn Control,
        model: &Model,
        pacer_factor: f64,
        seed: u64,
    ) -> Self {
        let start_bps = control.start_bps();
        // The serve loop's start: keyframes at the boost if the controller allows it already
        let start_boost = control.keyframe_boost() && !model.no_boost_before_rtt;
        let pacing = Pacing::for_stream(start_bps, model.fps, pacer_factor);
        let pacing = if start_boost {
            pacing
        } else {
            pacing.without_keyframe_boost()
        };
        let mut pacer = FramePacer::new(model.fps, KEEPALIVE, {
            let idrs = IdrScheduler::new(model.gop_frames, model.min_forced_idr);
            if model.first_idr_exempt {
                idrs.with_first_idr_exempt()
            } else {
                idrs
            }
        });
        pacer.set_receivers(true);
        pacer.request_keyframe_for(IdrReason::Join, Duration::ZERO);
        let proactive = ProactiveIdr::new(control.proactive_idr());
        Sim {
            wifi: scenario
                .wifi
                .then(|| Wifi::new(scenario.duration, seed, scenario.wifi_2)),
            model: *model,
            control,
            pacer_factor,
            base: Instant::now(),
            now: Duration::ZERO,
            events: BinaryHeap::new(),
            n: 0,
            rng_loss: Rng::new(seed),
            rng_size: Rng::new(seed ^ 0x5157),
            rng_rtcp: Rng::new(seed ^ 0xA11CE),
            rng_tick: Rng::new(seed ^ 0x71C4),
            rng_sr: Rng::new(seed ^ 0x5E4D),
            ticks: 0,
            last_tick: Duration::ZERO,
            applier_wake: None,
            pacer,
            wake_at: None,
            next_screen: 0,
            target_bps: start_bps,
            next_unit: 0,
            encoded_second: 0,
            pacing,
            pacing_version: 0,
            keyframe_boost: start_boost,
            bucket: TokenBucket::new(pacing),
            bucket_version: 0,
            channel: VecDeque::new(),
            lagged: false,
            gate_open: false,
            lag_pending: false,
            lag_last: None,
            keyframe_bytes: None,
            last_keyframe_bytes: 0,
            busy: false,
            current_published: Duration::ZERO,
            next_seq: 0,
            counters: Counters::default(),
            previous: None,
            last_skipped: 0,
            unique: HashMap::new(),
            last_report_at: None,
            held: HashMap::new(),
            held_order: VecDeque::new(),
            newest_sent: None,
            keyframe_start: None,
            budget: Budget::with_depth(model.resend_depth),
            sr_sent: Vec::new(),
            last_echoed: None,
            link_bps: scenario.link[0].1,
            loss: scenario.loss,
            loss_bad: false,
            delay: scenario.delay,
            rng_net: Rng::new(seed ^ 0xDE1A),
            slot_queue: VecDeque::new(),
            slot_next: Duration::ZERO,
            slot_watchdog: 0,
            queue: VecDeque::new(),
            backlog: 0,
            generation: 0,
            idr_units_hit: std::collections::HashSet::new(),
            idr_units: Vec::new(),
            proactive,
            resent: HashMap::new(),
            nacked_once: std::collections::HashSet::new(),
            originals_arrived: std::collections::HashSet::new(),
            idr_requested: None,
            encoder_busy_until: None,
            rtt_seen: false,
            newest: None,
            seen_sps: false,
            received: std::collections::HashSet::new(),
            nacks: BTreeMap::new(),
            cumulative_loss: 0,
            report_loss_mark: 0,
            report_newest_mark: None,
            jitter: 0.0,
            last_transit: None,
            last_pts: None,
            last_sr: None,
            units: BTreeMap::new(),
            next_decode: None,
            last_decoded: None,
            last_pli: None,
            last_keyframe_packet: None,
            out: Outcome {
                scenario: scenario.name,
                duration: scenario.duration,
                link: scenario.link.clone(),
                seconds: Vec::new(),
                changes: Vec::new(),
                queue_over_80: Duration::ZERO,
                queue_over_80_after_20: Duration::ZERO,
                queue_over_80_by_link: vec![Duration::ZERO; scenario.link.len()],
                sent_bytes: 0,
                dropped_bytes: 0,
                sent_bytes_after_20: 0,
                dropped_bytes_after_20: 0,
                lost_bytes: 0,
                drops: Vec::new(),
                plis: 0,
                idrs: 0,
                idrs_hit: 0,
                idrs_shown: 0,
                idr_log: Vec::new(),
                idr_shown_at: Vec::new(),
                pli_log: Vec::new(),
                proactive_idrs: Vec::new(),
                report_loss_max: 0.0,
                frames_decoded: 0,
                decoded_windows: Vec::new(),
                rtts: Vec::new(),
                resends: 0,
                asked: 0,
                asked_unique: 0,
                denied: [0; 4],
                packets_sent: 0,
                packets_never_received: 0,
                resent_bytes: 0,
                useless_resent_bytes: 0,
                fell_behind: Vec::new(),
                first_picture: None,
                startup_freeze: Duration::ZERO,
                idr_waits: Vec::new(),
                idr_packets_without_sps: Vec::new(),
                repairs: Vec::new(),
                held_for_a_repeat: 0,
            },
            sec_sent: 0,
            sec_delivered: 0,
            sec_goodput: 0,
            sec_queue_max: 0.0,
            sec_decoded: 0,
        }
    }

    /// Queues the timers and the scenario's link changes.
    fn start(&mut self, scenario: &Scenario) {
        let m = self.model;
        self.push(Duration::ZERO, Ev::Screen);
        self.push(Duration::ZERO, Ev::Measure);
        // Its own random numbers: the rest of the run is as without it
        let first_sr = if m.sender_reports_anywhere {
            m.sr_interval.mul_f64(self.rng_sr.unit())
        } else {
            Duration::ZERO
        };
        self.push(first_sr, Ev::SenderReport);
        let first_rr = m.rr_interval.mul_f64(self.rng_rtcp.around_one(m.rr_spread));
        self.push(first_rr, Ev::ReceiverReport);
        self.push(m.nack_process, Ev::NackProcess);
        if m.first_tick_anywhere {
            self.model.first_tick = m.tick.mul_f64(self.rng_tick.unit());
        }
        let first = self.tick_time(0);
        self.push(first, Ev::Tick);
        for &(at, bps) in &scenario.link[1..] {
            self.push(at, Ev::LinkRate(bps));
        }
    }

    /// Handles every event up to `end`.
    fn run_until(&mut self, end: Duration) {
        while self.events.peek().is_some_and(|q| q.at <= end) {
            let Some(q) = self.events.pop() else {
                break;
            };
            self.now = q.at;
            self.handle(q.ev);
        }
    }

    fn finish(mut self) -> Outcome {
        for (unit, (_, hit)) in self.idr_units.iter().zip(&mut self.out.idr_log) {
            *hit = self.idr_units_hit.contains(unit);
        }
        for asked in &mut self.out.proactive_idrs {
            let idr = self.out.idr_log.iter().position(|&(at, _)| at >= asked.at);
            asked.shown = idr.and_then(|i| self.out.idr_shown_at[i]);
        }
        self.out.packets_sent = self.counters.packets_sent;
        self.out.useless_resent_bytes = self
            .resent
            .iter()
            .filter(|(seq, _)| self.originals_arrived.contains(seq))
            .map(|(_, &(count, bytes))| count * bytes)
            .sum();
        self.out.packets_never_received = (0..self.newest.map_or(0, |n| n + 1))
            .filter(|seq| !self.received.contains(seq))
            .count() as u64;
        self.out
    }

    fn push(&mut self, at: Duration, ev: Ev) {
        self.n += 1;
        self.events.push(Queued { at, n: self.n, ev });
    }

    fn instant(&self, t: Duration) -> Instant {
        self.base + t
    }

    fn handle(&mut self, ev: Ev) {
        let t = self.now;
        match ev {
            Ev::Screen => {
                self.pacer.frame_arrived(t);
                self.encoder_poll();
                self.next_screen += 1;
                let next = Duration::from_secs(1) * self.next_screen as u32 / self.model.screen_hz;
                self.push(next, Ev::Screen);
            }
            Ev::Wake(at) => {
                if self.wake_at == Some(at) {
                    self.wake_at = None;
                    self.encoder_poll();
                }
            }
            Ev::Publish(nals) => {
                for nal in nals {
                    if self.channel.len() >= self.model.channel_capacity {
                        self.channel.pop_front();
                        self.lagged = true;
                    }
                    self.channel.push_back(nal);
                }
                self.session_take();
            }
            Ev::SessionFree => {
                self.busy = false;
                self.session_take();
            }
            Ev::Wire(packet) => self.wire(packet),
            Ev::LinkOut(generation) => self.link_out(generation),
            Ev::Arrive(packet) => self.arrive(packet),
            Ev::Feedback(feedback) => self.feedback(feedback),
            Ev::SlotWatchdog(generation) => {
                if generation == self.slot_watchdog {
                    self.slot_dequeue();
                }
            }
            Ev::ReceiverReport => self.receiver_report(),
            Ev::SenderReport => {
                if self.counters.packets_sent > 0 {
                    let id = self.sr_sent.len();
                    self.sr_sent.push(t);
                    self.wire(Packet::Sr(id));
                }
                self.push(t + self.model.sr_interval, Ev::SenderReport);
            }
            Ev::HeldNack(seq) => self.answer_now(&[seq]),
            Ev::NackProcess => {
                self.send_nacks(false);
                self.push(t + self.model.nack_process, Ev::NackProcess);
            }
            Ev::Measure => self.measure(),
            Ev::Tick => self.tick(),
            Ev::ApplierWake(at) => {
                if self.applier_wake == Some(at) {
                    self.applier_wake = None;
                    let change = self.control.retry(t);
                    let boost = self.control.keyframe_boost();
                    self.applied(change, boost);
                    self.wake_applier();
                }
            }
            Ev::LinkRate(bps) => {
                self.link_bps = bps;
                self.generation += 1;
                if let Some(head) = self.queue.front() {
                    let done = t + self.serialization(head.wire_bytes(&self.model));
                    self.push(done, Ev::LinkOut(self.generation));
                }
            }
        }
    }

    // --- The encoder ---

    /// The longest wait in the session's queue, as the backpressure reads it: only while the
    /// session counts (a receiver report within the last 3 s).
    fn pressure_wait(&self) -> Duration {
        let healthy = self
            .last_report_at
            .is_some_and(|at| self.now.saturating_sub(at) < HEALTH_WINDOW)
            || self.now < self.model.pressure_grace;
        if healthy && self.busy {
            self.now.saturating_sub(self.current_published)
        } else {
            Duration::ZERO
        }
    }

    fn encoder_poll(&mut self) {
        let t = self.now;
        // The capture thread is inside the encode: nothing is polled until it returns
        if let Some(busy) = self.encoder_busy_until.filter(|&busy| t < busy) {
            if self.wake_at.is_none_or(|at| at < busy) {
                self.wake_at = Some(busy);
                self.push(busy, Ev::Wake(busy));
            }
            return;
        }
        if let Some(encode) = self.pacer.poll_under(t, self.pressure_wait()) {
            self.produce(encode.idr, encode.pts);
        }
        if let Some(at) = self.pacer.next_wakeup() {
            let at = at.max(t + Duration::from_micros(1)).max(t);
            if self.wake_at != Some(at) {
                self.wake_at = Some(at);
                self.push(at, Ev::Wake(at));
            }
        }
    }

    fn produce(&mut self, idr: bool, pts: Duration) {
        let m = self.model;
        let unit = self.next_unit;
        self.next_unit += 1;
        self.encoded_second += 1;
        let nals: Vec<(NalKind, usize)> = if idr {
            self.out.idrs += 1;
            self.out.idr_log.push((self.now, false));
            self.out.idr_shown_at.push(None);
            self.idr_units.push(unit);
            if let Some(at) = self.idr_requested.take() {
                self.out.idr_waits.push((at, self.now));
            }
            let mean = m.idr_bytes_by_target.map_or(m.idr_bytes, |(low, high)| {
                let over = (f64::from(self.target_bps) - 2_500_000.0) / 1_500_000.0;
                low + (high - low) * over.clamp(0.0, 1.0)
            });
            let bytes = mean * self.rng_size.around_one(m.idr_spread);
            // The STAP-A with the SPS (20 bytes) and the PPS (8), with its header and lengths
            vec![(NalKind::Sps, 33), (NalKind::Idr, bytes as usize)]
        } else {
            let target = (f64::from(self.target_bps) * m.target_filled).max(m.qp_ceiling_bps);
            let ceiling = f64::from(m.ceiling_bps);
            let rate = (self.wifi.as_ref()).map_or(target, |w| w.rate(self.now, target, ceiling));
            let bytes = rate / f64::from(m.fps) / 8.0 * self.rng_size.around_one(m.p_spread);
            vec![(NalKind::P, bytes as usize)]
        };
        let unit_packets = nals
            .iter()
            .map(|&(_, bytes)| payload_sizes(bytes).len() as u32)
            .sum();
        let encode_time = if self.next_unit == 1 {
            m.first_encode_time
        } else {
            m.encode_time
        };
        let published = self.now + encode_time;
        self.encoder_busy_until = Some(published);
        let nals = nals
            .into_iter()
            .map(|(kind, bytes)| Nal {
                kind,
                bytes,
                unit,
                pts,
                unit_packets,
                published,
            })
            .collect();
        self.push(published, Ev::Publish(nals));
    }

    /// The serve loop's poll of the rule, as `main.rs` does it.
    fn poll_proactive(&mut self) {
        let t = self.now;
        let c = &self.counters;
        let totals = Totals {
            started: Duration::ZERO,
            keyframe_requests: c.keyframe_requests,
            too_old: self.out.denied[0],
            too_old_at: t,
            report: c.report_at.map(|at| ReportTotals {
                at,
                number: c.reports,
                highest: c.highest as u32,
                lost: c.total_lost,
                too_old: c.too_old_at_report,
            }),
        };
        self.proactive.observe(0, t, totals);
        // As the streamer knows it: once the encoder published it
        let last_idr = self
            .out
            .idr_log
            .iter()
            .enumerate()
            .rev()
            .map(|(i, &(at, _))| {
                at + if i == 0 {
                    self.model.first_encode_time
                } else {
                    self.model.encode_time
                }
            })
            .find(|&at| at <= t);
        let wait = self.pressure_wait();
        if let Some(trigger) = self.proactive.poll(t, wait, last_idr) {
            self.out.proactive_idrs.push(ProactiveAsked {
                at: t,
                trigger,
                missing: self.nacks.len(),
                frozen: t.saturating_sub(self.last_decoded.unwrap_or_default()),
                shown: None,
            });
            self.request_keyframe(IdrReason::Proactive);
        }
    }

    fn request_keyframe(&mut self, reason: IdrReason) {
        self.idr_requested.get_or_insert(self.now);
        self.pacer.request_keyframe_for(reason, self.now);
        self.encoder_poll();
    }

    // --- The session (`video::forward_frames_paced`) ---

    /// `video::LagRequests::poll`.
    fn lag_poll(&mut self) -> bool {
        if !self.lag_pending
            || self
                .lag_last
                .is_some_and(|last| self.now.saturating_sub(last) < LAG_REQUEST_INTERVAL)
        {
            return false;
        }
        self.lag_pending = false;
        self.lag_last = Some(self.now);
        true
    }

    fn fell_behind(&mut self) {
        self.lag_pending = true;
        if self.lag_poll() {
            self.request_keyframe(IdrReason::Lag);
        }
    }

    fn session_take(&mut self) {
        let t = self.now;
        while !self.busy {
            if std::mem::take(&mut self.lagged) {
                self.gate_open = false;
                self.out.fell_behind.push((t, Duration::ZERO));
                self.fell_behind();
            }
            let Some(nal) = self.channel.pop_front() else {
                break;
            };
            self.current_published = nal.published;
            if nal.kind == NalKind::Sps {
                self.lag_pending = false;
                self.keyframe_bytes = Some(0);
            } else if self.lag_poll() {
                self.request_keyframe(IdrReason::Lag);
            }
            if let Some(bytes) = self.keyframe_bytes.as_mut() {
                *bytes += nal.bytes;
                if nal.kind == NalKind::Idr {
                    self.last_keyframe_bytes = *bytes;
                    self.keyframe_bytes = None;
                }
            }
            let waited = t.saturating_sub(nal.published);
            let limit = queue_limit(Some(self.pacing), self.last_keyframe_bytes);
            if self.gate_open && !nal.kind.keyframe() && waited > limit {
                self.gate_open = false;
                self.out.fell_behind.push((t, waited));
                self.fell_behind();
                continue;
            }
            if !self.gate_open && nal.kind != NalKind::Sps {
                continue;
            }
            self.gate_open = true;
            self.write(nal);
        }
    }

    /// Schedules `nal`'s packets through the bucket; the session is busy until the last.
    fn write(&mut self, nal: Nal) {
        if self.bucket_version != self.pacing_version {
            self.bucket.set_pacing(self.pacing);
            self.bucket_version = self.pacing_version;
        }
        let sizes = payload_sizes(nal.bytes);
        let times = self.bucket.schedule(
            self.instant(self.now),
            sizes.iter().map(|s| s + RTP_HEADER),
            nal.kind.keyframe(),
        );
        let mut last = self.now;
        for (i, (&payload, at)) in sizes.iter().zip(times).enumerate() {
            let at = at.duration_since(self.base);
            let rtp = Rtp {
                seq: self.next_seq,
                payload,
                unit: nal.unit,
                unit_packets: nal.unit_packets,
                pts: nal.pts,
                keyframe: nal.kind.keyframe(),
                starts_keyframe: nal.kind == NalKind::Sps && i == 0,
                nal: nal.kind,
                resend: false,
                first_sent: at,
            };
            self.next_seq += 1;
            self.push(at, Ev::Wire(Packet::Rtp(rtp)));
            last = last.max(at);
        }
        self.busy = true;
        self.push(last, Ev::SessionFree);
    }

    /// A packet leaves the streamer: counted, held for resends, onto the link.
    fn wire(&mut self, packet: Packet) {
        let t = self.now;
        if let Packet::Rtp(rtp) = packet {
            let bytes = (rtp.payload + RTP_HEADER) as u64;
            self.sec_sent += bytes;
            if rtp.resend {
                self.out.resends += 1;
                self.out.resent_bytes += bytes;
                let entry = self.resent.entry(rtp.seq).or_insert((0, bytes));
                entry.0 += 1;
            } else {
                let c = &mut self.counters;
                c.packets_sent += 1;
                c.bytes_sent += rtp.payload as u64;
                if rtp.keyframe {
                    c.keyframe_bytes_sent += rtp.payload as u64;
                }
                if rtp.starts_keyframe {
                    c.keyframes_sent += 1;
                    self.keyframe_start = Some(rtp.seq);
                }
                self.newest_sent = Some(rtp.seq);
                self.held.insert(
                    rtp.seq,
                    Held {
                        rtp,
                        at: t,
                        bytes: rtp.payload + RTP_HEADER,
                        last_resent: None,
                    },
                );
                self.held_order.push_back(rtp.seq);
                self.expire_held();
            }
        }
        self.enqueue(packet);
    }

    fn expire_held(&mut self) {
        while let Some(&seq) = self.held_order.front() {
            match self.held.get(&seq) {
                Some(h) if self.now.saturating_sub(h.at) <= MAX_AGE => break,
                Some(_) => {
                    self.held.remove(&seq);
                }
                None => {}
            }
            self.held_order.pop_front();
        }
    }

    /// The NACK responder's, from the reports the streamer has now.
    fn resend_interval(&self) -> Duration {
        let reports = self.counters.recent.iter().flatten();
        resend_interval(reports.map(|r| (self.now.saturating_sub(r.at), r.rtt)))
    }

    /// The NACK responder's answer (`nack_responder::NackResponder::answer`).
    /// The NACKed sequence numbers, through the item 48 hold being evaluated.
    fn answer(&mut self, seqs: &[u64]) {
        let t = self.now;
        let rtt = self.resend_interval();
        let mut now = Vec::new();
        for &seq in seqs {
            let first = self.nacked_once.insert(seq);
            let young = |extra: Duration| {
                self.held
                    .get(&seq)
                    .is_some_and(|h| t.saturating_sub(h.at) < rtt + extra)
            };
            match self.model.resend_hold {
                ResendHold::None => now.push(seq),
                ResendHold::Repeat if first => self.out.held_for_a_repeat += 1,
                ResendHold::Age(extra) if first && young(extra) => self.out.held_for_a_repeat += 1,
                ResendHold::Delay(delay) => self.push(t + delay, Ev::HeldNack(seq)),
                _ => now.push(seq),
            }
        }
        self.answer_now(&now);
    }

    fn answer_now(&mut self, seqs: &[u64]) {
        let t = self.now;
        self.expire_held();
        let reference = f64::from(self.target_bps);
        let interval = self.resend_interval();
        let now = self.instant(t);
        for &seq in seqs {
            let Some(held) = self.held.get_mut(&seq) else {
                self.out.denied[0] += 1;
                continue;
            };
            let denial = if t.saturating_sub(held.at) > MAX_AGE {
                Some(0)
            } else if self.keyframe_start.is_some_and(|start| seq < start) {
                Some(1)
            } else if held
                .last_resent
                .is_some_and(|at| t.saturating_sub(at) < interval)
            {
                Some(2)
            } else if !self.budget.take(held.bytes, reference, now) {
                Some(3)
            } else {
                None
            };
            if let Some(reason) = denial {
                self.out.denied[reason] += 1;
            } else {
                held.last_resent = Some(t);
                let rtp = Rtp {
                    resend: true,
                    ..held.rtp
                };
                self.wire(Packet::Rtp(rtp));
            }
        }
    }

    fn feedback(&mut self, feedback: Feedback) {
        let t = self.now;
        match feedback {
            Feedback::Nack(seqs) => {
                self.out.asked += seqs.len() as u64;
                for &seq in &seqs {
                    let fresh = self
                        .unique
                        .get(&seq)
                        .is_none_or(|&at| t.saturating_sub(at) >= UNIQUE_NACK_WINDOW);
                    if fresh {
                        self.unique.insert(seq, t);
                        self.counters.packets_asked_unique += 1;
                        self.out.asked_unique += 1;
                    }
                }
                self.answer(&seqs);
            }
            Feedback::Pli => {
                self.counters.keyframe_requests += 1;
                self.request_keyframe(if self.now < self.model.early_pli_as_join {
                    IdrReason::Join
                } else {
                    IdrReason::Viewer
                });
            }
            Feedback::Report(report) => {
                // `feedback::record_rtcp`: a report echoing the same sender report as the one
                // before carries no new RTT
                let repeat = report.sr.is_some() && report.sr.map(|(id, _)| id) == self.last_echoed;
                self.last_echoed = report.sr.map(|(id, _)| id);
                let rtt = report.sr.filter(|_| !repeat).and_then(|(id, since)| {
                    self.sr_sent
                        .get(id)
                        .map(|&sent| t.saturating_sub(sent).saturating_sub(since))
                });
                self.out.report_loss_max = self.out.report_loss_max.max(report.fraction_lost);
                let c = &mut self.counters;
                c.reports += 1;
                c.report_at = Some(t);
                c.highest = report.highest;
                c.total_lost = report.total_lost;
                c.too_old_at_report = self.out.denied[0];
                c.recent.rotate_right(1);
                c.recent[0] = Some(ReportPoint {
                    at: t,
                    rtt,
                    jitter: report.jitter,
                    fraction_lost: report.fraction_lost,
                    highest: report.highest as u32,
                    total_lost: report.total_lost,
                });
                self.last_report_at = Some(t);
                if let Some(rtt) = rtt {
                    self.out.rtts.push((t, rtt));
                    self.rtt_seen = true;
                }
            }
        }
    }

    // --- The link (netem loss, then tbf) ---

    fn serialization(&self, wire_bytes: usize) -> Duration {
        Duration::from_secs_f64(wire_bytes as f64 * 8.0 / f64::from(self.link_bps))
    }

    fn limit(&self) -> usize {
        (f64::from(self.link_bps) / 8.0 * self.model.tbf_latency.as_secs_f64()) as usize
            + self.model.tbf_burst
    }

    fn enqueue(&mut self, packet: Packet) {
        let t = self.now;
        let wire = packet.wire_bytes(&self.model);
        let after_20 = t >= Duration::from_secs(20);
        self.out.sent_bytes += wire as u64;
        if after_20 {
            self.out.sent_bytes_after_20 += wire as u64;
        }
        if self.lost() {
            self.out.lost_bytes += wire as u64;
            return;
        }
        if self.backlog + wire > self.limit() {
            if let Packet::Rtp(rtp) = packet
                && rtp.keyframe
                && self.idr_units_hit.insert(rtp.unit)
            {
                self.out.idrs_hit += 1;
            }
            self.out.dropped_bytes += wire as u64;
            if after_20 {
                self.out.dropped_bytes_after_20 += wire as u64;
            }
            self.out.drops.push(t);
            return;
        }
        self.queue.push_back(packet);
        self.backlog += wire;
        if self.queue.len() == 1 {
            self.push(t + self.serialization(wire), Ev::LinkOut(self.generation));
        }
    }

    /// netem's loss for the next packet.
    fn lost(&mut self) -> bool {
        if let Some(wifi) = &mut self.wifi
            && wifi.loses(self.now)
        {
            return true;
        }
        match self.loss {
            Loss::None => false,
            Loss::Random(p) => self.rng_loss.unit() < p,
            Loss::Gilbert { p, r, bad, good } => {
                gilbert_elliott(&mut self.loss_bad, &mut self.rng_loss, (p, r, bad, good))
            }
        }
    }

    /// netem's delay: the packet reaches the browser 50 ms later, give or take the jitter, or
    /// when a slot lets it out.
    fn delay(&mut self, packet: Packet) {
        let t = self.now;
        let one_way = self.model.one_way;
        match self.delay {
            Delay::Fixed => self.push(t + one_way, Ev::Arrive(packet)),
            Delay::Jitter(jitter) => {
                let at = (t + one_way + jitter.mul_f64(2.0 * self.rng_net.unit()))
                    .saturating_sub(jitter);
                self.push(at, Ev::Arrive(packet));
            }
            Delay::Slot { .. } => {
                self.slot_queue.push_back((t + one_way, packet));
                // An enqueue runs the queue at once (__qdisc_run)
                self.slot_dequeue();
            }
        }
    }

    /// sch_netem's dequeue with slots: a slot drawn anew whenever the head is due past the
    /// current one; out while the head is due and the slot open; else the watchdog for the
    /// later of the two.
    fn slot_dequeue(&mut self) {
        let Delay::Slot { mean, sd } = self.delay else {
            return;
        };
        let t = self.now;
        while let Some(&(due, packet)) = self.slot_queue.front() {
            if self.slot_next < due {
                let next = mean.as_secs_f64() + sd.as_secs_f64() * self.rng_net.normal();
                self.slot_next = if next >= 0.0 {
                    t + Duration::from_secs_f64(next)
                } else {
                    t.saturating_sub(Duration::from_secs_f64(-next))
                };
            }
            if due <= t && self.slot_next <= t {
                self.slot_queue.pop_front();
                self.push(t, Ev::Arrive(packet));
                continue;
            }
            self.slot_watchdog += 1;
            let at = due.max(self.slot_next);
            self.push(at, Ev::SlotWatchdog(self.slot_watchdog));
            return;
        }
    }

    fn link_out(&mut self, generation: u64) {
        if generation != self.generation {
            return;
        }
        let t = self.now;
        let Some(packet) = self.queue.pop_front() else {
            return;
        };
        self.backlog -= packet.wire_bytes(&self.model);
        self.delay(packet);
        if let Some(head) = self.queue.front() {
            let done = t + self.serialization(head.wire_bytes(&self.model));
            self.push(done, Ev::LinkOut(self.generation));
        }
    }

    /// RTCP from the browser: 50 ms, no queue, no loss.
    fn send_back(&mut self, feedback: Feedback) {
        let mut at = self.now + self.model.one_way;
        if let (Some(wifi), Feedback::Report(report)) = (&mut self.wifi, &feedback) {
            at = wifi.report_arrives(at, report.sr.map(|(id, _)| id));
        }
        self.push(at, Ev::Feedback(feedback));
    }

    // --- The browser ---

    fn arrive(&mut self, packet: Packet) {
        let t = self.now;
        let rtp = match packet {
            Packet::Sr(id) => {
                self.last_sr = Some((id, t));
                return;
            }
            Packet::Rtp(rtp) => rtp,
        };
        self.sec_delivered += (rtp.payload + RTP_HEADER) as u64;
        if !rtp.resend {
            self.originals_arrived.insert(rtp.seq);
        }
        if rtp.keyframe {
            self.last_keyframe_packet = Some(t);
        }
        let fresh = self.received.insert(rtp.seq);
        if fresh {
            self.sec_goodput += (rtp.payload + RTP_HEADER) as u64;
            if rtp.resend {
                self.out.repairs.push(t.saturating_sub(rtp.first_sent));
            }
        }
        match self.newest {
            None => {
                self.newest = Some(rtp.seq);
                self.report_newest_mark = Some(rtp.seq.saturating_sub(1));
            }
            Some(newest) if rtp.seq > newest => {
                for seq in newest + 1..rtp.seq {
                    self.nacks.insert(
                        seq,
                        NackEntry {
                            sent_at: None,
                            retries: 0,
                        },
                    );
                }
                self.cumulative_loss += (rtp.seq - newest - 1) as i64;
                self.newest = Some(rtp.seq);
                // RFC 3550 jitter, between frames, in-order packets that are not resends
                if !rtp.resend && self.last_pts != Some(rtp.pts) {
                    let transit = t.as_secs_f64() - rtp.pts.as_secs_f64();
                    if let Some(last) = self.last_transit {
                        self.jitter += ((transit - last).abs() - self.jitter) / 16.0;
                    }
                    self.last_transit = Some(transit);
                    self.last_pts = Some(rtp.pts);
                }
                self.send_nacks(true);
            }
            Some(_) => {
                self.nacks.remove(&rtp.seq);
                if fresh {
                    self.cumulative_loss -= 1;
                }
            }
        }
        if !fresh {
            return;
        }
        // libwebrtc's H264SpsPpsTracker: an IDR slice with no SPS and PPS known yet is dropped
        // and a keyframe asked for at once (`kRequestKeyframe`). The NACK module already counted
        // the packet as received, so it is never asked for again and the IDR never completes.
        // Only the first IDR can meet this: the SPS and PPS are kept, and every IDR uses the
        // same ids. Reordering (I1) can bring a slice before them.
        match rtp.nal {
            NalKind::Sps => self.seen_sps = true,
            NalKind::Idr if !self.seen_sps => {
                self.out.idr_packets_without_sps.push(t);
                // One PLI for the burst (I1 of 2026-12-17: pliCount 1 at 0.35 s, the next ones
                // ~200-250 ms apart: the keyframe wait below)
                if self
                    .last_pli
                    .is_none_or(|at| t.saturating_sub(at) >= self.model.pli_after_no_keyframe)
                {
                    self.send_pli();
                }
                return;
            }
            _ => {}
        }
        let unit = self.units.entry(rtp.unit).or_insert(Unit {
            total: rtp.unit_packets,
            got: 0,
            keyframe: rtp.keyframe,
            max_seq: rtp.seq,
        });
        unit.got += 1;
        unit.max_seq = unit.max_seq.max(rtp.seq);
        self.decode();
    }

    /// Shows what can be shown: the next frame if whole, else a later whole IDR.
    fn decode(&mut self) {
        let whole = |u: &Unit| u.got >= u.total;
        loop {
            let next = match self.next_decode {
                Some(n) if self.units.get(&n).is_some_and(whole) => Some(n),
                _ => {
                    let from = self.next_decode.unwrap_or(0);
                    self.units
                        .range(from..)
                        .find(|(_, u)| u.keyframe && whole(u))
                        .map(|(&k, _)| k)
                }
            };
            let Some(n) = next else {
                return;
            };
            let max_seq = self.units[&n].max_seq;
            if self.units[&n].keyframe {
                self.out.idrs_shown += 1;
                if let Some(i) = self.idr_units.iter().position(|&unit| unit == n) {
                    self.out.idr_shown_at[i] = Some(self.now);
                }
            }
            self.units = self.units.split_off(&(n + 1));
            self.next_decode = Some(n + 1);
            if let Some(previous) = self.last_decoded.filter(|&at| at < Duration::from_secs(3)) {
                self.out.startup_freeze = self.out.startup_freeze.max(self.now - previous);
            }
            self.last_decoded = Some(self.now);
            self.out.first_picture.get_or_insert(self.now);
            self.out.frames_decoded += 1;
            self.sec_decoded += 1;
            // libwebrtc's ClearUpTo: nothing before a frame shown is asked for again
            self.nacks = self.nacks.split_off(&(max_seq + 1));
        }
    }

    /// The NACK list (libwebrtc's `GetNackBatch`): on a new packet (`fresh`), the entries not
    /// sent yet (the reordering wait is always 0: see the module documentation); on the
    /// periodic pass, those due again.
    fn send_nacks(&mut self, fresh: bool) {
        let t = self.now;
        let (retry, retries) = (self.model.nack_retry, self.model.nack_retries);
        let mut batch = Vec::new();
        self.nacks.retain(|&seq, e| {
            let due = match e.sent_at {
                None => true,
                Some(at) => !fresh && t.saturating_sub(at) >= retry,
            };
            if due {
                batch.push(seq);
                e.sent_at = Some(t);
                e.retries += 1;
            }
            e.retries < retries
        });
        if !batch.is_empty() {
            self.send_back(Feedback::Nack(batch));
        }
    }

    fn send_pli(&mut self) {
        self.last_pli = Some(self.now);
        self.out.plis += 1;
        self.out.pli_log.push(self.now);
        self.send_back(Feedback::Pli);
    }

    fn receiver_report(&mut self) {
        let t = self.now;
        if let Some(newest) = self.newest {
            let mark = self.report_newest_mark.unwrap_or(newest);
            let expected = newest.saturating_sub(mark) as i64;
            let lost = self.cumulative_loss - self.report_loss_mark;
            let fraction_lost = if expected > 0 && lost > 0 {
                (lost as f64 / expected as f64).min(255.0 / 256.0)
            } else {
                0.0
            };
            self.report_newest_mark = Some(newest);
            self.report_loss_mark = self.cumulative_loss;
            let report = Report {
                fraction_lost,
                jitter: Duration::from_secs_f64(self.jitter),
                highest: newest,
                total_lost: self.cumulative_loss,
                sr: self.last_sr.map(|(id, at)| (id, t.saturating_sub(at))),
            };
            self.send_back(Feedback::Report(report));
        }
        let next = self
            .model
            .rr_interval
            .mul_f64(self.rng_rtcp.around_one(self.model.rr_spread));
        self.push(t + next, Ev::ReceiverReport);
    }

    // --- Measuring, the PLI timer, the controller ---

    fn measure(&mut self) {
        let t = self.now;
        let m = self.model;
        let fill = self.backlog as f64 / self.limit() as f64;
        self.sec_queue_max = self.sec_queue_max.max(fill);
        if fill > 0.8 {
            self.out.queue_over_80 += m.step;
            if t >= Duration::from_secs(20) {
                self.out.queue_over_80_after_20 += m.step;
            }
            let at = self.out.link.iter().rposition(|&(from, _)| from <= t);
            self.out.queue_over_80_by_link[at.unwrap_or(0)] += m.step;
        }
        // libwebrtc: no frame to show for 3 s asks for a keyframe, unless one is arriving
        let since = self
            .last_decoded
            .into_iter()
            .chain(self.last_pli)
            .max()
            .unwrap_or(Duration::ZERO);
        let arriving = self
            .last_keyframe_packet
            .is_some_and(|k| t.saturating_sub(k) < m.keyframe_arriving);
        // Before the first keyframe shown, 200 ms (once a packet came: an active stream)
        let after = if self.out.idrs_shown == 0 {
            m.pli_after_no_keyframe
        } else {
            m.pli_after
        };
        if self.newest.is_some() && t.saturating_sub(since) >= after && !arriving {
            self.send_pli();
        }
        if t.as_millis()
            .is_multiple_of(proactive_idr::POLL_INTERVAL.as_millis())
        {
            self.poll_proactive();
        }
        // The harness samples the browser every 0.5 s
        if t.as_millis().is_multiple_of(500) {
            self.out.decoded_windows.push((t, self.out.frames_decoded));
        }
        self.push(t + m.step, Ev::Measure);
    }

    fn tick(&mut self) {
        let t = self.now;
        let mut current = self.counters;
        for report in current.recent.iter_mut().skip(self.model.reports_kept) {
            *report = None;
        }
        // The session with 4 reports kept of 5 a second lost the RTT in runs of seconds, as the
        // sender reports drifted against the ticks: as recorded, not as this clock would have it
        if self.model.reports_kept < 5
            && self.model.rr_interval * 5 < self.model.tick * 2
            && let Some(wifi) = &self.wifi
            && !wifi.second(t).2
        {
            current
                .recent
                .iter_mut()
                .flatten()
                .for_each(|report| report.rtt = None);
        }
        let mut rtt = None;
        let mut counts = (0, 0, false);
        if current.packets_sent > 0 {
            let previous = self.previous.replace(current).unwrap_or(current);
            let sample = sample_between(&previous, &current, t);
            rtt = sample.rtt;
            counts = (sample.packets_sent, sample.packets_asked, sample.new_report);
            self.control.observe(0, sample);
        }
        let skipped = self.pacer.skipped();
        if skipped > self.last_skipped {
            self.control.encoder_skipped();
        }
        let skipped_second = skipped - self.last_skipped;
        self.last_skipped = skipped;
        let outcome = self.control.tick(t);
        let boost = self.control.keyframe_boost();
        self.applied(outcome.change, boost);
        self.wake_applier();
        let seconds = t.saturating_sub(self.last_tick).as_secs_f64().max(1e-3);
        self.last_tick = t;
        self.out.seconds.push(Second {
            at: t,
            target_bps: self.target_bps,
            rtt,
            sent_bps: self.sec_sent as f64 * 8.0 / seconds,
            delivered_bps: self.sec_delivered as f64 * 8.0 / seconds,
            goodput_bps: self.sec_goodput as f64 * 8.0 / seconds,
            queue_max: self.sec_queue_max,
            decoded: self.sec_decoded,
            encoded: self.encoded_second,
            skipped: skipped_second,
            decreased: outcome.decreased,
            signal: outcome.signal,
            probe: outcome.probe,
            packets_sent: counts.0,
            packets_asked: counts.1,
            new_report: counts.2,
            note: outcome.note,
        });
        self.sec_sent = 0;
        self.sec_delivered = 0;
        self.sec_goodput = 0;
        self.sec_queue_max = 0.0;
        self.sec_decoded = 0;
        self.encoded_second = 0;
        self.ticks += 1;
        let next = self.tick_time(self.ticks);
        self.push(next.max(t), Ev::Tick);
    }

    /// Tick `k`'s time: on the 1 s grid from the first, early or late by up to the jitter.
    fn tick_time(&mut self, k: u32) -> Duration {
        let m = self.model;
        let jitter = m.tick_jitter.mul_f64(2.0 * self.rng_tick.unit());
        (m.first_tick + m.tick * k + jitter).saturating_sub(m.tick_jitter)
    }

    /// A rate change (from a tick or a wakeup) and the keyframe boost: the encoder's target
    /// and the session's pacing follow.
    fn applied(&mut self, change: Option<u32>, boost: bool) {
        let boost = boost && (self.rtt_seen || !self.model.no_boost_before_rtt);
        if let Some(bps) = change {
            self.out.changes.push((self.now, self.target_bps, bps));
            self.target_bps = bps;
        }
        if change.is_some() || boost != self.keyframe_boost {
            self.keyframe_boost = boost;
            let pacing = Pacing::for_stream(self.target_bps, self.model.fps, self.pacer_factor);
            self.pacing = if boost {
                pacing
            } else {
                pacing.without_keyframe_boost()
            };
            self.pacing_version += 1;
        }
    }

    /// The serve loop's wakeup for a change the applier holds back, a little late.
    fn wake_applier(&mut self) {
        let Some(due) = self.control.due_at() else {
            self.applier_wake = None;
            return;
        };
        if self.applier_wake.is_some_and(|at| at >= due) {
            return;
        }
        let late = self.model.wake_lateness.mul_f64(self.rng_tick.unit());
        let at = (due + late).max(self.now);
        self.applier_wake = Some(at);
        self.push(at, Ev::ApplierWake(at));
    }
}

/// The numbers of a run, as the harness's analyze.py takes them where it has the same ones.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub scenario: &'static str,
    pub duration: Duration,
    /// Rate changes down, and direction reversals over all changes (analyze.py's)
    pub decreases: usize,
    pub reversals: usize,
    /// Decreases from 20 s on
    pub decreases_after_20: usize,
    /// The applied target from 20 s on: lowest, highest
    pub target_after_20: (u32, u32),
    /// From when the target stays within 15% of its median over the last 20 s (None: it does
    /// not by the end)
    pub settled_at: Option<Duration>,
    /// When the applier first changed to the ceiling
    pub ceiling_at: Option<Duration>,
    /// The applier's cadence: the shortest gap between two changes, and the longest between
    /// two increases of the first climb (the changes up to the first decrease)
    pub shortest_gap: Option<Duration>,
    pub climb_gap: Option<Duration>,
    pub queue_over_80_after_20: Duration,
    /// The buffer over 80% full from a fall of the link's rate to its next change (the longest, of
    /// several falls); None without one
    pub queue_over_80_per_fall: Option<Duration>,
    /// Bytes the full buffer dropped, per byte put on the link: in all, and from 20 s on
    pub dropped_share: f64,
    pub dropped_share_after_20: f64,
    /// What the browser got from 20 s on, bit/s: in all, and each packet once
    pub delivered_after_20: f64,
    pub goodput_after_20: f64,
    /// Stalls of 1 s or more (0.5 s samples), in all and after adaptation (analyze.py: from
    /// the first decrease + 5 s, a stall counting whole if it overlaps)
    pub stalls: usize,
    pub stall_time: Duration,
    /// Each stall of 1 s or more: from, how long
    pub stall_list: Vec<(Duration, Duration)>,
    pub stall_time_after_adaptation: Duration,
    pub plis_per_minute: f64,
    pub fps: f64,
    /// Reports with the RTT within 50 ms of the run's lowest, and 300 ms or more over it
    pub rtt_low: usize,
    pub rtt_high: usize,
    /// After a link drop (scenario H, at 30 s): how long the buffer kept dropping
    pub overflow_after_drop: Option<Duration>,
    /// The controller's decreases by signal (kind, count)
    pub decrease_signals: BTreeMap<&'static str, usize>,
    /// Decreases that did not have NACKs for 2% or more of the packets (over the 2 s up to it)
    /// at each of the last two reports
    pub decreases_without_nacks: usize,
    /// NACKed packets (each once a second) per packet sent: over the run, and the highest of
    /// the 2 s windows ending at a report
    pub nack_share: f64,
    pub nack_window_max: f64,
    /// The highest report RTT over the lowest
    pub rtt_spread: Duration,
    /// Probes (item 44): started, passed, failed, and the most failures within 15 s
    pub probes: (usize, usize, usize),
    pub probe_failures_in_15_s: usize,
    /// After the link went back up (H, at 60 s): how long until the target reached 3.5 Mbit/s
    /// (None: not by the end)
    pub recovery: Option<Duration>,
    /// The longest time at the floor after a decrease (the start, before the first climb,
    /// left out)
    pub floor_after_decrease: Duration,
    /// From the buffer's first drop to the controller's first decrease at or after it (to the
    /// end if none); None without a drop
    pub overflow_reaction: Option<Duration>,
    /// Resent, and resent for nothing (the original arrived), bit/s over the run
    pub resent_bps: f64,
    pub useless_resent_bps: f64,
    /// Item 46: the session's drop-until-SPS episodes in the first 5 s; the longest stall
    /// starting in the first 3 s (analyze.py's 0.5 s samples, any length); when the first
    /// picture showed
    pub drops_until_sps_first_5: usize,
    pub startup_stall: Duration,
    pub first_picture: Option<Duration>,
    /// The longest freeze after the first picture, starting before 3 s (frame to frame)
    pub startup_freeze: Duration,
}

impl Outcome {
    pub fn summary(&self, ceiling_bps: u32, link_drop: Option<Duration>) -> Summary {
        let s20 = Duration::from_secs(20);
        let directions: Vec<bool> = self.changes.iter().map(|&(_, a, b)| b > a).collect();
        let reversals = directions.windows(2).filter(|w| w[0] != w[1]).count();
        let decreases: Vec<Duration> = self
            .changes
            .iter()
            .filter(|&&(_, a, b)| b < a)
            .map(|&(t, _, _)| t)
            .collect();
        let late: Vec<&Second> = self.seconds.iter().filter(|s| s.at >= s20).collect();
        let target_after_20 = (
            late.iter().map(|s| s.target_bps).min().unwrap_or(0),
            late.iter().map(|s| s.target_bps).max().unwrap_or(0),
        );
        let tail: Vec<u32> = self
            .seconds
            .iter()
            .filter(|s| s.at + s20 >= self.duration)
            .map(|s| s.target_bps)
            .collect();
        let settled_at = median(&tail).and_then(|settled| {
            let inside = |s: &Second| (f64::from(s.target_bps) - settled).abs() <= 0.15 * settled;
            match self.seconds.iter().rposition(|s| !inside(s)) {
                None => self.seconds.first().map(|s| s.at),
                Some(i) => self.seconds.get(i + 1).map(|s| s.at),
            }
        });
        let ceiling_at = self
            .changes
            .iter()
            .find(|&&(_, _, to)| to >= ceiling_bps)
            .map(|&(at, _, _)| at);
        let gap = |w: &[(Duration, u32, u32)]| w[1].0 - w[0].0;
        let shortest_gap = self.changes.windows(2).map(gap).min();
        let climb = self.changes.iter().take_while(|&&(_, a, b)| b > a).count();
        let climb_gap = self.changes[..climb].windows(2).map(gap).max();
        let share = |dropped: u64, sent: u64| dropped as f64 / (sent.max(1)) as f64;
        let delivered_after_20 =
            late.iter().map(|s| s.delivered_bps).sum::<f64>() / late.len().max(1) as f64;
        let goodput_after_20 =
            late.iter().map(|s| s.goodput_bps).sum::<f64>() / late.len().max(1) as f64;

        // analyze.py's stalls: a 0.5 s sample with no new frame starts one at the sample
        // before; it ends at the next sample that has one
        let mut stalls = Vec::new();
        let mut since = None;
        for w in self.decoded_windows.windows(2) {
            let ((a_at, a), (b_at, b)) = (w[0], w[1]);
            if b <= a {
                since = since.or(Some(a_at));
            } else if let Some(from) = since.take() {
                stalls.push((from, b_at - from));
            }
        }
        if let (Some(from), Some(&(end, _))) = (since, self.decoded_windows.last()) {
            stalls.push((from, end - from));
        }
        let startup_stall = stalls
            .iter()
            .filter(|&&(from, _)| from < Duration::from_secs(3))
            .map(|&(_, l)| l)
            .max()
            .unwrap_or_default();
        let long: Vec<(Duration, Duration)> = stalls
            .into_iter()
            .filter(|&(_, l)| l >= Duration::from_millis(900))
            .collect();
        let adapted = decreases.first().copied().unwrap_or_default() + Duration::from_secs(5);
        let minutes = self.duration.as_secs_f64() / 60.0;
        let lowest = self.rtts.iter().map(|&(_, r)| r).min().unwrap_or_default();
        let mut decrease_signals = BTreeMap::new();
        for s in &self.seconds {
            if let Some(kind) = s.signal {
                *decrease_signals.entry(kind).or_insert(0) += 1;
            }
        }
        // The NACKed share over the 2 s up to each second, at the seconds with a new report
        let window = |i: usize| {
            let from = i.saturating_sub(1);
            let w = &self.seconds[from..=i];
            let sent: u64 = w.iter().map(|s| s.packets_sent).sum();
            let asked: u64 = w.iter().map(|s| s.packets_asked).sum();
            asked as f64 / sent.max(1) as f64
        };
        let mut at_reports: Vec<f64> = Vec::new();
        let mut decreases_without_nacks = 0;
        for (i, s) in self.seconds.iter().enumerate() {
            if s.new_report {
                at_reports.push(window(i));
            }
            let backed = at_reports.len() >= 2
                && at_reports.iter().rev().take(2).all(|&share| share >= 0.02);
            if s.decreased && !backed {
                decreases_without_nacks += 1;
            }
        }
        let sent: u64 = self.seconds.iter().map(|s| s.packets_sent).sum();
        let asked: u64 = self.seconds.iter().map(|s| s.packets_asked).sum();
        let count = |kind: &str| {
            self.seconds
                .iter()
                .filter(|s| s.probe == Some(kind))
                .count()
        };
        let failures: Vec<Duration> = self
            .seconds
            .iter()
            .filter(|s| s.probe == Some("fail"))
            .map(|s| s.at)
            .collect();
        let probe_failures_in_15_s = failures
            .iter()
            .map(|&t| {
                failures
                    .iter()
                    .filter(|&&u| u >= t && u < t + Duration::from_secs(15))
                    .count()
            })
            .max()
            .unwrap_or(0);
        // The link back up: the first rise of its rate
        let recovery = self
            .link
            .windows(2)
            .find(|w| w[1].1 > w[0].1)
            .and_then(|w| {
                let back = w[1].0;
                let at_back = self
                    .changes
                    .iter()
                    .rfind(|&&(t, _, _)| t <= back)
                    .map_or(0, |&(_, _, to)| to);
                if at_back >= 3_500_000 {
                    return Some(Duration::ZERO);
                }
                self.changes
                    .iter()
                    .find(|&&(t, _, to)| t > back && to >= 3_500_000)
                    .map(|&(t, _, _)| t - back)
            });
        // At the floor after a decrease (one decided at the floor too): until the target is
        // over it again
        let mut floor_after_decrease = Duration::ZERO;
        let mut down_since = None;
        for s in &self.seconds {
            if s.target_bps > FLOOR_1080P30_BPS {
                if let Some(since) = down_since.take() {
                    floor_after_decrease = floor_after_decrease.max(s.at - since);
                }
            } else if s.decreased {
                down_since = down_since.or(Some(s.at));
            }
        }
        if let Some(since) = down_since {
            floor_after_decrease = floor_after_decrease.max(self.duration.saturating_sub(since));
        }
        let highest = self.rtts.iter().map(|&(_, r)| r).max().unwrap_or_default();
        let overflow_after_drop = link_drop.map(|at| {
            self.drops
                .iter()
                .filter(|&&d| d >= at && d < at + Duration::from_secs(30))
                .max()
                .map_or(Duration::ZERO, |&d| d - at)
        });
        Summary {
            scenario: self.scenario,
            duration: self.duration,
            decreases: decreases.len(),
            reversals,
            decreases_after_20: decreases.iter().filter(|&&t| t >= s20).count(),
            target_after_20,
            settled_at,
            ceiling_at,
            shortest_gap,
            climb_gap,
            queue_over_80_after_20: self.queue_over_80_after_20,
            queue_over_80_per_fall: self
                .link
                .windows(2)
                .zip(&self.queue_over_80_by_link[1..])
                .filter(|(rates, _)| rates[1].1 < rates[0].1)
                .map(|(_, &over)| over)
                .max(),
            dropped_share: share(self.dropped_bytes, self.sent_bytes),
            dropped_share_after_20: share(self.dropped_bytes_after_20, self.sent_bytes_after_20),
            delivered_after_20,
            goodput_after_20,
            stalls: long.len(),
            stall_time: long.iter().map(|&(_, l)| l).sum(),
            stall_list: long.clone(),
            stall_time_after_adaptation: long
                .iter()
                .filter(|&&(s, l)| s + l > adapted)
                .map(|&(_, l)| l)
                .sum(),
            plis_per_minute: f64::from(self.plis) / minutes,
            fps: f64::from(self.frames_decoded) / self.duration.as_secs_f64(),
            rtt_low: self
                .rtts
                .iter()
                .filter(|&&(_, r)| r < lowest + Duration::from_millis(50))
                .count(),
            rtt_high: self
                .rtts
                .iter()
                .filter(|&&(_, r)| r >= lowest + Duration::from_millis(300))
                .count(),
            overflow_after_drop,
            decrease_signals,
            decreases_without_nacks,
            nack_share: asked as f64 / sent.max(1) as f64,
            nack_window_max: at_reports.iter().copied().fold(0.0, f64::max),
            rtt_spread: highest.saturating_sub(lowest),
            probes: (count("start"), count("pass"), count("fail")),
            probe_failures_in_15_s,
            recovery,
            floor_after_decrease,
            overflow_reaction: self.drops.first().map(|&first| {
                self.seconds
                    .iter()
                    .find(|s| s.decreased && s.at >= first)
                    .map_or(self.duration, |s| s.at)
                    .saturating_sub(first)
            }),
            drops_until_sps_first_5: self
                .fell_behind
                .iter()
                .filter(|&&(at, _)| at < Duration::from_secs(5))
                .count(),
            startup_stall,
            first_picture: self.first_picture,
            startup_freeze: self.startup_freeze,
            resent_bps: self.resent_bytes as f64 * 8.0 / self.duration.as_secs_f64(),
            useless_resent_bps: self.useless_resent_bytes as f64 * 8.0
                / self.duration.as_secs_f64(),
        }
    }
}

/// The middle value (the mean of the two middle ones for an even count).
fn median(values: &[u32]) -> Option<f64> {
    let mut v: Vec<u32> = values.to_vec();
    v.sort_unstable();
    match v.len() {
        0 => None,
        n if n % 2 == 1 => Some(f64::from(v[n / 2])),
        n => Some((f64::from(v[n / 2 - 1]) + f64::from(v[n / 2])) / 2.0),
    }
}

/// When a scenario's link drops (H: the first change to a lower rate).
pub fn link_drop(scenario: &Scenario) -> Option<Duration> {
    scenario
        .link
        .windows(2)
        .find(|w| w[1].1 < w[0].1)
        .map(|w| w[1].0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::send_pacer::DEFAULT_PACER_FACTOR;

    const S: Duration = Duration::from_secs(1);

    /// A controller that never moves the rate.
    struct Fixed(u32);

    impl Control for Fixed {
        fn start_bps(&self) -> u32 {
            self.0
        }
        fn observe(&mut self, _viewer: u32, _sample: Sample) {}
        fn encoder_skipped(&mut self) {}
        fn tick(&mut self, _now: Duration) -> TickOutcome {
            TickOutcome {
                applied_bps: self.0,
                change: None,
                decreased: false,
                signal: None,
                probe: None,
                note: String::new(),
            }
        }
    }

    fn scenario(name: &str, seconds: u64) -> Scenario {
        Scenario {
            duration: S * seconds as u32,
            ..Scenario::by_name(name).unwrap()
        }
    }

    fn fixed(bps: u32, scenario: &Scenario, seed: u64) -> Outcome {
        let mut control = Fixed(bps);
        run(
            scenario,
            &mut control,
            &Model::default(),
            DEFAULT_PACER_FACTOR,
            seed,
        )
    }

    fn current(scenario: &Scenario, seed: u64) -> Outcome {
        let model = Model::default();
        let mut control = Current::new(model.ceiling_bps, Tuning::default());
        run(scenario, &mut control, &model, DEFAULT_PACER_FACTOR, seed)
    }

    /// The same with the first climb of the netem runs and of the criteria recorded from them: 6%
    /// of the ceiling a second. (What the faster one costs a weak link has its own test.)
    fn slow_start(scenario: &Scenario, seed: u64) -> Outcome {
        let model = Model::default();
        let mut control = Current::new(model.ceiling_bps, Tuning::before_fast_start());
        run(scenario, &mut control, &model, DEFAULT_PACER_FACTOR, seed)
    }

    /// This build's controller with the start as at item 45.
    fn item_45_start(scenario: &Scenario, seed: u64) -> Outcome {
        let model = Model::default().item_45_start();
        let mut control = Current::new(model.ceiling_bps, Tuning::default());
        run(scenario, &mut control, &model, DEFAULT_PACER_FACTOR, seed)
    }

    /// Item 46 b, the calibration: the start as at item 45 drops until the SPS at ~1.0-1.1 s
    /// in every scenario (the netem runs of 2026-12-17: 1.0-1.1 s, waits of 422-448 ms), and
    /// on I1 the browser loses the first IDR (a slice before the STAP-A with the SPS and PPS) in
    /// most seeds, asks for one at ~0.19 s and gets it ~0.85 s later (recorded: 0.19 s, +844
    /// ms). Seeds 1-10.
    #[test]
    fn test_item_46_the_start_as_at_item_45_drops_at_1_s() {
        let mut i1_lost_first_idr = 0;
        for name in ["C", "A", "E2", "G", "I1", "H", "J"] {
            for seed in 1..=10 {
                let o = item_45_start(&scenario(name, 10), seed);
                let &(at, waited) = o.fell_behind.first().expect("a drop");
                assert!(
                    (900..=1_100).contains(&at.as_millis()),
                    "{name} {seed}: {at:?}"
                );
                assert!(
                    (400..=480).contains(&waited.as_millis()),
                    "{name} {seed}: {waited:?}"
                );
                let &(asked, served) = o
                    .idr_waits
                    .iter()
                    .find(|(asked, _)| *asked > Duration::ZERO)
                    .expect("a requested IDR");
                let wait = served - asked;
                if name == "I1" && !o.idr_packets_without_sps.is_empty() {
                    i1_lost_first_idr += 1;
                    assert!(
                        (150..=250).contains(&asked.as_millis()),
                        "{seed}: {asked:?}"
                    );
                    assert!((780..=900).contains(&wait.as_millis()), "{seed}: {wait:?}");
                } else {
                    assert!(o.idr_packets_without_sps.is_empty());
                    assert!(wait <= 120 * MS, "{name} {seed}: {wait:?}");
                }
            }
        }
        assert!(i1_lost_first_idr >= 6, "{i1_lost_first_idr} of 10");
    }

    /// Item 46 c, seeds 1-10: no drop until the SPS in the first 5 s in C, A, E2, G or I1; no
    /// freeze over 0.5 s after the first picture in the first 3 s; the first picture no later
    /// than with the start as at item 45 (I1's ~0.6 s earlier: the IDR for the lost first one
    /// is served at once).
    #[test]
    fn test_item_46_no_drop_at_the_start() {
        for name in ["C", "A", "E2", "G", "I1"] {
            for seed in 1..=10 {
                let now = current(&scenario(name, 10), seed).summary(4_000_000, None);
                let before = item_45_start(&scenario(name, 10), seed).summary(4_000_000, None);
                assert_eq!(now.drops_until_sps_first_5, 0, "{name} {seed}");
                assert!(now.startup_freeze <= 500 * MS, "{name} {seed}: {now:?}");
                assert!(
                    now.first_picture <= before.first_picture,
                    "{name} {seed}: {:?} {:?}",
                    now.first_picture,
                    before.first_picture
                );
                if name == "I1" && before.first_picture > Some(Duration::from_secs(1)) {
                    let earlier = before.first_picture.unwrap() - now.first_picture.unwrap();
                    assert!(earlier >= 400 * MS, "{seed}: {earlier:?}");
                }
            }
        }
    }

    #[test]
    fn test_payload_sizes_follow_the_fu_a_split() {
        assert_eq!(payload_sizes(1_188), [1_188]);
        // 1 188 bytes past the header byte: 1 186 in the first fragment, 2 in the second
        assert_eq!(payload_sizes(1_189), [1_188, 4]);
        let idr = payload_sizes(87_000);
        assert_eq!(idr.len(), 74);
        assert_eq!(idr.iter().sum::<usize>(), 87_000 - 1 + 2 * 74);
    }

    #[test]
    fn test_under_the_link_the_rtt_is_the_base_and_nothing_drops() {
        let o = fixed(1_500_000, &scenario("C", 20), 1);
        assert!(!o.rtts.is_empty());
        for &(_, rtt) in &o.rtts {
            assert!(rtt >= 100 * MS && rtt < 110 * MS, "{rtt:?}");
        }
        assert_eq!(o.dropped_bytes, 0);
        assert_eq!(o.plis, 0);
        assert!(o.frames_decoded > 0);
    }

    #[test]
    fn test_the_encoder_skips_what_the_pacer_cannot_send() {
        // 1.5 Mbit/s: the pacer sends 1.95, the encoder makes ~3.4 at its QP ceiling
        let o = fixed(1_500_000, &scenario("C", 20), 1);
        let late: Vec<&Second> = o.seconds.iter().filter(|s| s.at >= 5 * S).collect();
        let skipped: u64 = late.iter().map(|s| s.skipped).sum();
        let encoded: u32 = late.iter().map(|s| s.encoded).sum();
        assert!(skipped > 0);
        assert!(f64::from(encoded) / (late.len() as f64) < 25.0, "{encoded}");
        let sent = late.iter().map(|s| s.sent_bps).sum::<f64>() / late.len() as f64;
        // The pacer's 1.3 x, the IDRs' boost and the RTP headers
        assert!((1_800_000.0..2_400_000.0).contains(&sent), "{sent}");
    }

    #[test]
    fn test_over_the_link_the_buffer_fills_to_400_ms_and_drops() {
        // 4 Mbit/s into 2.5: the pacer alone sends 5.2
        let o = fixed(4_000_000, &scenario("E2", 20), 1);
        let worst = o.rtts.iter().map(|&(_, r)| r).max().unwrap();
        assert!(worst >= 480 * MS && worst <= 520 * MS, "{worst:?}");
        assert!(o.dropped_bytes > 0);
        assert!(o.queue_over_80 > 5 * S, "{:?}", o.queue_over_80);
    }

    #[test]
    fn test_a_link_change_reaches_the_buffer() {
        // 2.2 Mbit/s, ~3 on the wire with the pacer's 1.3 x: fits 6, not 2.5 (from 30 s), and 6
        // again from 60 s
        let o = fixed(2_200_000, &scenario("H", 90), 1);
        assert!(o.drops.iter().all(|&d| d >= 30 * S));
        assert!(o.drops.iter().any(|&d| d < 60 * S));
        assert!(o.drops.iter().all(|&d| d < 62 * S));
    }

    /// An RTP packet of unit `unit` (`total` packets) for [`Sim::arrive`].
    fn rtp(seq: u64, unit: u64, total: u32, keyframe: bool) -> Packet {
        Packet::Rtp(Rtp {
            seq,
            payload: 1_000,
            unit,
            unit_packets: total,
            pts: Duration::from_millis(33 * unit),
            keyframe,
            starts_keyframe: false,
            nal: if keyframe { NalKind::Idr } else { NalKind::P },
            resend: false,
            first_sent: Duration::ZERO,
        })
    }

    #[test]
    fn test_the_decoder_freezes_on_a_lost_packet_until_a_whole_idr() {
        let scenario = scenario("C", 10);
        let mut control = Fixed(2_000_000);
        let model = Model::default();
        let mut sim = Sim::new(&scenario, &mut control, &model, DEFAULT_PACER_FACTOR, 1);
        // The SPS and PPS came before (else the browser drops the IDR's slices)
        sim.seen_sps = true;
        // An IDR in 2 packets, then a P frame in 2 whose second is lost, then a whole P frame
        for (seq, unit, total, key) in [(0, 0, 2, true), (1, 0, 2, true), (2, 1, 2, false)] {
            sim.arrive(rtp(seq, unit, total, key));
        }
        assert_eq!(sim.out.frames_decoded, 1);
        sim.arrive(rtp(4, 2, 1, false));
        // The gap asked for at once; the whole P frame waits for the one before it
        assert_eq!(sim.out.frames_decoded, 1);
        assert!(sim.nacks.contains_key(&3));
        assert!(
            sim.events
                .iter()
                .any(|q| matches!(&q.ev, Ev::Feedback(Feedback::Nack(s)) if s == &[3]))
        );
        // A whole IDR later: shown, and the NACK for the frame before it dropped
        sim.arrive(rtp(5, 3, 1, true));
        assert_eq!(sim.out.frames_decoded, 2);
        assert!(sim.nacks.is_empty());
        // The lost packet, late: nothing more to show
        sim.arrive(rtp(3, 1, 2, false));
        assert_eq!(sim.out.frames_decoded, 2);
    }

    /// libwebrtc's H264SpsPpsTracker: an IDR slice before any SPS and PPS is dropped (counted
    /// received, never asked for again) and a keyframe asked for; the IDR never completes.
    #[test]
    fn test_an_idr_slice_before_the_sps_and_pps_is_lost_to_the_browser() {
        let scenario = scenario("C", 10);
        let mut control = Fixed(2_000_000);
        let model = Model::default();
        let mut sim = Sim::new(&scenario, &mut control, &model, DEFAULT_PACER_FACTOR, 1);
        let packet = |seq, nal| {
            Packet::Rtp(Rtp {
                seq,
                payload: 1_000,
                unit: 0,
                unit_packets: 4,
                pts: Duration::ZERO,
                keyframe: true,
                starts_keyframe: seq == 0,
                nal,
                resend: false,
                first_sent: Duration::ZERO,
            })
        };
        // An IDR slice overtakes the STAP-A with the SPS and PPS
        sim.arrive(packet(2, NalKind::Idr));
        for (seq, nal) in [(0, NalKind::Sps), (1, NalKind::Idr), (3, NalKind::Idr)] {
            sim.arrive(packet(seq, nal));
        }
        assert_eq!(sim.out.frames_decoded, 0);
        assert_eq!(sim.out.idr_packets_without_sps.len(), 1);
        assert_eq!(sim.out.plis, 1);
        assert!(sim.nacks.is_empty(), "never asked for again");
    }

    #[test]
    fn test_a_resend_that_completes_the_frame_unfreezes_the_picture() {
        let scenario = scenario("C", 10);
        let mut control = Fixed(2_000_000);
        let model = Model::default();
        let mut sim = Sim::new(&scenario, &mut control, &model, DEFAULT_PACER_FACTOR, 1);
        sim.seen_sps = true;
        for (seq, unit, total, key) in [(0, 0, 1, true), (1, 1, 2, false), (3, 2, 1, false)] {
            sim.arrive(rtp(seq, unit, total, key));
        }
        assert_eq!(sim.out.frames_decoded, 1);
        sim.arrive(rtp(2, 1, 2, false));
        assert_eq!(sim.out.frames_decoded, 3);
    }

    #[test]
    fn test_a_run_is_reproducible() {
        let a = current(&scenario("A", 30), 7);
        let b = current(&scenario("A", 30), 7);
        assert_eq!(a.changes, b.changes);
        assert_eq!(a.drops, b.drops);
        assert_eq!(a.frames_decoded, b.frames_decoded);
    }

    /// Item 44's criteria (by the harm done, not the reversals; they replace item 40's), seeds
    /// 1-5 (the example runs 20): from 20 s on the queue over 80% at most 2% of the time, on H
    /// at most 4 s after the link's fall instead; under 1% of the bytes dropped; stalls at most
    /// 7490a6f's + 1 s (recorded: [`RECORDED_7490A6F_STALLS`]); at most one failed probe in 15 s;
    /// H back to 3.5 Mbit/s within 60 s of the link's return; J never at the floor 20 s after a
    /// decrease.
    /// Kept from item 40: C at the ceiling by 14 s with no decrease, H's overflow under 3 s.
    #[test]
    fn test_item_44_criteria_hold_with_this_controller() {
        for seed in 1..=5 {
            for name in ["A", "E2", "C", "F", "H", "I1", "I2", "J"] {
                let sc = scenario(name, Scenario::by_name(name).unwrap().duration.as_secs());
                let s = slow_start(&sc, seed).summary(4_000_000, link_drop(&sc));
                let frozen = recorded_7490a6f_stall(name, seed).expect("recorded");
                let after_20 = sc.duration - 20 * S;
                assert!(s.probe_failures_in_15_s <= 1, "{s:?}");
                // Where the link's rate falls, by the fall: 4 s at most
                if let Some(over) = s.queue_over_80_per_fall {
                    assert!(over <= 4 * S, "{s:?}");
                    assert!(over > Duration::ZERO, "{s:?}");
                } else {
                    assert!(s.queue_over_80_after_20 <= after_20 / 50, "{s:?}");
                }
                assert!(s.dropped_share < 0.01, "{s:?}");
                assert!(s.stall_time <= frozen + S, "{s:?}\n{frozen:?}");
                match name {
                    "C" => {
                        assert!(s.ceiling_at.is_some_and(|t| t <= 14 * S), "{s:?}");
                        assert_eq!(s.decreases, 0, "{s:?}");
                    }
                    "H" => {
                        // (how long it overflows after the drop: over 200 seeds, below)
                        assert!(s.overflow_after_drop.is_some(), "{s:?}");
                        assert!(s.recovery.is_some_and(|d| d <= 60 * S), "{s:?}");
                    }
                    "J" => assert!(s.floor_after_decrease <= 20 * S, "{s:?}"),
                    _ => {}
                }
            }
        }
    }

    /// `f` of seeds 1 to `seeds`, on every core.
    fn over_seeds<T: Send>(seeds: u64, f: impl Fn(u64) -> T + Sync) -> Vec<T> {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get() as u64);
        let f = &f;
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..cores)
                .map(|w| {
                    let mine = (1..=seeds).filter(move |seed| seed % cores == w);
                    scope.spawn(move || mine.map(f).collect::<Vec<T>>())
                })
                .collect();
            let done = workers.into_iter().map(|w| w.join().expect("a run"));
            done.flatten().collect()
        })
    }

    /// H: how long the buffer keeps dropping after the link's fall: the mean, s, and the share of
    /// the seeds at 3 s or more.
    fn h_overflow(tuning: Tuning, seeds: u64) -> (f64, f64) {
        let h = Scenario::by_name("H").unwrap();
        let after = over_seeds(seeds, |seed| {
            let model = Model::default();
            let mut control = Current::new(model.ceiling_bps, tuning);
            run(&h, &mut control, &model, DEFAULT_PACER_FACTOR, seed)
                .summary(model.ceiling_bps, link_drop(&h))
                .overflow_after_drop
                .map_or(0.0, |d| d.as_secs_f64())
        });
        let long = after.iter().filter(|&&s| s >= 3.0).count();
        let n = seeds as f64;
        (after.iter().sum::<f64>() / n, long as f64 / n)
    }

    /// Item 44's 3 s, over 200 seeds (it was each of seeds 1-5: one of them at 2.8 s, and at 3.2
    /// with 300 ms of resend budget, the mean the same): under 3 s in the mean, at most a fifth of
    /// the seeds at 3 s or more. 1000 seeds in groups of 200: 2.40-2.59 s, 7-15.5%. It does not see
    /// the RTT's decreases (without them: 2.67 s, 17.5%): on H the NACKs come as soon. E2's, below,
    /// does.
    #[test]
    fn test_h_overflows_under_3_s_after_the_drop() {
        let holds = |(mean, long): (f64, f64)| mean < 3.0 && long <= 0.20;
        let now = h_overflow(Tuning::default(), 200);
        assert!(holds(now), "{now:?}");
        // It fails a controller that does not remember the capacity (22 s, every seed)
        let forgets = Tuning {
            capacity_memory: false,
            ..Tuning::default()
        };
        let forgets = h_overflow(forgets, 20);
        assert!(!holds(forgets), "{forgets:?}");
    }

    /// E2's first 20 s: the proactive IDRs asked per run, and the share of them asked with the
    /// browser missing nothing.
    fn e2_proactive(tuning: Tuning, seeds: u64) -> (f64, f64) {
        let sc = scenario("E2", 20);
        let counts = over_seeds(seeds, |seed| {
            let model = Model::default();
            let mut control = Current::new(model.ceiling_bps, tuning);
            let o = run(&sc, &mut control, &model, DEFAULT_PACER_FACTOR, seed);
            let for_nothing = o.proactive_idrs.iter().filter(|p| p.missing == 0).count();
            (o.proactive_idrs.len(), for_nothing)
        });
        let asked: usize = counts.iter().map(|c| c.0).sum();
        let for_nothing: usize = counts.iter().map(|c| c.1).sum();
        (
            asked as f64 / seeds as f64,
            for_nothing as f64 / asked.max(1) as f64,
        )
    }

    /// Over 200 seeds, how many are asked a run: 0.63 +- 0.02 in 1000 seeds in groups of 200
    /// (0.60-0.65), so the limits are 5 standard deviations off or more. 1.00 without the RTT's
    /// decreases, 0.89 with two RTTs in a row, 0 with a rule that never asks.
    /// The share asked with nothing missing (item 51 had a limit on it) is only printed: it falls
    /// to 0% when the controller gets worse, since every run then overflows and every IDR is
    /// needed. Now 40.8 +- 2.8% (37.2-44.1).
    #[test]
    fn test_e2_asks_for_a_proactive_idr_in_half_to_three_quarters_of_the_runs() {
        let holds = |asked: f64| (0.50..=0.75).contains(&asked);
        let measure = |what: &str, tuning: Tuning, seeds: u64| {
            let (asked, for_nothing) = e2_proactive(tuning, seeds);
            println!(
                "{what}: {asked:.2} proactive IDRs a run, {:.1}% of them with nothing missing",
                for_nothing * 100.0
            );
            asked
        };
        let now = measure("now", Tuning::before_fast_start(), 200);
        assert!(holds(now), "{now}");
        let no_rtt = Tuning {
            rtt_rise_congested: 60 * S,
            rtt_step_congested: 60 * S,
            ..Tuning::before_fast_start()
        };
        let late = Tuning {
            rtt_persistence: 2,
            ..Tuning::before_fast_start()
        };
        for (what, tuning) in [("no decrease for the RTT", no_rtt), ("a late one", late)] {
            let worse = measure(what, tuning, 100);
            assert!(!holds(worse), "{what}: {worse}");
        }
    }

    /// A real queue that drains before the next report: 2.5 Mbit/s, 25 ms each way, 100 ms of
    /// buffer, five reports a second, 4 minutes. The capacity is right there, and discarding it
    /// lets the link fill again: over 200 seeds the drop and the stalls stay within 20% of
    /// aa7c515's, and do not without the 30 s between two discards (`Tuning::discard_apart`).
    #[test]
    fn test_a_short_real_queue_keeps_its_capacity() {
        let sc = Scenario {
            duration: Duration::from_secs(240),
            ..Scenario::fixed("short queue", 2_500_000, 0.0)
        };
        let model = Model {
            one_way: 25 * MS,
            tbf_latency: 100 * MS,
            tbf_burst: 0,
            ..Model::default()
        }
        .five_reports_a_second();
        let measure = |what: &str, tuning: Tuning| {
            let runs = over_seeds(200, |seed| {
                let mut control = Current::new(model.ceiling_bps, tuning);
                let o = run(&sc, &mut control, &model, DEFAULT_PACER_FACTOR, seed);
                let s = o.summary(model.ceiling_bps, None);
                (s.dropped_share * 100.0, s.stall_time.as_secs_f64())
            });
            let mean =
                |f: fn(&(f64, f64)) -> f64| runs.iter().map(f).sum::<f64>() / runs.len() as f64;
            let (drop, stall) = (mean(|r| r.0), mean(|r| r.1));
            println!("{what}: {drop:.3}% dropped, {stall:.2} s stalled");
            (drop, stall)
        };
        let before = measure("aa7c515", Tuning::before_wifi_2());
        let now = measure("now", Tuning::before_fast_start());
        let any = Tuning {
            discard_apart: Duration::ZERO,
            ..Tuning::before_fast_start()
        };
        let any = measure("without the 30 s", any);
        assert!(
            now.0 <= before.0 * 1.2 && now.1 <= before.1 * 1.2,
            "{before:?} {now:?}"
        );
        assert!(
            any.0 > before.0 * 1.2 && any.1 > before.1 * 1.2,
            "{before:?} {any:?}"
        );
    }

    /// The first Wi-Fi session, 6 seeds: before, an RTT peak cost the rate for the rest of the run
    /// (no queue is there); now the decrease is undone, a cap that comes anyway is probed, and the
    /// bursts are resent in time.
    #[test]
    fn test_on_wifi_the_target_and_the_picture_hold_better() {
        let sc = Scenario::wifi();
        for five in [false, true] {
            let runs = |tuning: Tuning, model: Model| {
                let model = if five {
                    model.five_reports_a_second()
                } else {
                    model
                };
                let (mut target, mut stalls, mut undone) = (0.0, 0.0, 0);
                for seed in 1..=6 {
                    let mut control = Current::new(model.ceiling_bps, tuning);
                    let o = run(&sc, &mut control, &model, DEFAULT_PACER_FACTOR, seed);
                    assert!(o.drops.is_empty(), "no queue here");
                    let after = o.seconds.iter().filter(|s| s.at > 20 * S);
                    target += after.map(|s| f64::from(s.target_bps)).sum::<f64>();
                    stalls += o.summary(model.ceiling_bps, None).stall_time.as_secs_f64();
                    undone += o
                        .seconds
                        .iter()
                        .filter(|s| s.note == "decrease undone")
                        .count();
                }
                (target / (6.0 * 186.0), stalls / 6.0, undone)
            };
            let before = runs(Tuning::before_wifi(), Model::default().before_wifi());
            let now = runs(Tuning::default(), Model::default());
            assert_eq!(before.2, 0);
            assert!(now.2 >= 3, "{now:?}");
            assert!(now.0 > before.0, "target: {before:?} {now:?}");
            assert!(now.1 < before.1 / 1.5, "stalls: {before:?} {now:?}");
        }
    }

    /// Item 42: with the ticks up to 20 ms off, this build's applier climbs C one step a second
    /// (the wakeup at the end of its interval) and never makes two changes within a second.
    /// 7490a6f's left steps to the tick after, 2 s apart, as the recorded C did (its longest
    /// climb gap in seeds 1-5: 1.98-2.02 s, recorded before it left in item 49).
    #[test]
    fn test_the_applier_keeps_its_second_on_jittered_ticks() {
        let c = scenario("C", 30);
        for seed in 1..=5 {
            let s = current(&c, seed).summary(4_000_000, None);
            assert!(s.shortest_gap.is_some_and(|g| g >= S), "{s:?}");
            assert!(s.climb_gap.is_some_and(|g| g <= 1100 * MS), "{s:?}");
            assert!(s.ceiling_at.is_some_and(|t| t <= 13 * S), "{s:?}");
        }
    }

    #[test]
    fn test_gilbert_elliott_loses_about_2_4_percent_in_bursts() {
        let mut rng = Rng::new(7);
        let mut bad = false;
        let n = 1_000_000;
        let (mut lost, mut runs, mut previous) = (0, 0, false);
        for _ in 0..n {
            let l = gilbert_elliott(&mut bad, &mut rng, (0.01, 0.3, 0.7, 0.001));
            if l {
                lost += 1;
                if !previous {
                    runs += 1;
                }
            }
            previous = l;
        }
        // In the bad state 1/31 of the time (p / (p + r)), 70% lost there, 0.1% elsewhere
        let share = f64::from(lost) / f64::from(n);
        assert!((0.021..0.026).contains(&share), "{share}");
        // Lost packets come together (1.0 for random loss)
        let run = f64::from(lost) / f64::from(runs);
        assert!(run > 1.5, "{run}");
    }

    #[test]
    fn test_netem_jitter_reorders_and_the_browser_nacks_the_late_ones() {
        let o = fixed(2_000_000, &scenario("I1", 20), 1);
        // Nothing lost (but a few reordered packets still on their way when the run ends), but
        // packets late past the next NACK pass were asked for
        assert!(
            o.packets_never_received <= 10,
            "{}",
            o.packets_never_received
        );
        assert!(
            o.asked_unique * 5 > o.packets_sent,
            "{} of {}",
            o.asked_unique,
            o.packets_sent
        );
        let rtts: Vec<Duration> = o.rtts.iter().map(|&(_, r)| r).collect();
        let (low, high) = (rtts.iter().min().unwrap(), rtts.iter().max().unwrap());
        assert!(*low >= 80 * MS && *high <= 121 * MS, "{low:?} {high:?}");
    }

    #[test]
    fn test_netem_slots_delay_in_order() {
        let o = fixed(2_000_000, &scenario("I2", 20), 1);
        assert_eq!(o.asked, 0);
        assert_eq!(o.packets_never_received, 0);
        let rtts: Vec<Duration> = o.rtts.iter().map(|&(_, r)| r).collect();
        let (low, high) = (rtts.iter().min().unwrap(), rtts.iter().max().unwrap());
        assert!(
            *low >= 100 * MS && *high > *low + 5 * MS,
            "{low:?} {high:?}"
        );
    }

    /// Item 43: the controller does not lower the rate for the RTT or the jitter on I1 or I2
    /// (the RTT stays within 100 ms of its lowest), and on J only for NACKs at 2% or more at
    /// the last two reports. 7490a6f's did the same (seeds 1-10, recorded before it left in item
    /// 49: I1 2 decreases each, all for NACKs, at the floor, ~2.0 Mbit/s of goodput from 20 s;
    /// I2 none; J 1 decrease for NACKs in seeds 3, 8 and 9); this build's no longer stays at the
    /// floor on I1 (item 45): see the module doc.
    #[test]
    fn test_item_43_jitter_alone_never_lowers_the_rate_and_j_only_with_nacks() {
        for seed in 1..=10 {
            let run = |name: &str| current(&scenario(name, 60), seed).summary(4_000_000, None);
            let i1 = run("I1");
            assert!(i1.rtt_spread < 100 * MS, "{i1:?}");
            assert!(i1.decrease_signals.keys().all(|&k| k == "nacks"), "{i1:?}");
            let i2 = run("I2");
            assert!(i2.rtt_spread < 100 * MS, "{i2:?}");
            assert_eq!((i2.decreases, i2.reversals), (0, 0), "{i2:?}");
            assert!(i2.decrease_signals.is_empty(), "{i2:?}");
            let j = run("J");
            assert_eq!(j.decreases_without_nacks, 0, "{j:?}");
        }
    }

    /// E2 seeds 10 and 63: two reports between two ticks, the second without an RTT. The RTT of the
    /// first (164 and 293 ms) reaches the controller, and it does not climb again.
    #[test]
    fn test_the_controller_sees_every_rtt_the_reports_bring() {
        for (seed, rtt) in [(10, 164), (63, 293)] {
            let o = slow_start(&scenario("E2", 12), seed);
            let is_it = |r: &Duration| r.abs_diff(Duration::from_millis(rtt)) <= MS;
            let mut reports = o.rtts.iter();
            let &(at, _) = reports.find(|(_, r)| is_it(r)).expect("the report");
            let tick = o.seconds.iter().position(|s| s.at >= at).unwrap();
            assert!(o.seconds[tick].rtt.as_ref().is_some_and(is_it), "{seed}");
            let climbs = o.seconds[tick - 1..]
                .windows(2)
                .take_while(|w| !w[1].decreased)
                .filter(|w| w[1].target_bps > w[0].target_bps);
            assert_eq!(climbs.count(), 0, "{seed}");
            // At every tick the newest the reports brought since the one before, if any did
            for w in o.seconds.windows(2) {
                let mut since = o.rtts.iter().rev();
                let newest = since.find(|&&(t, _)| t > w[0].at && t <= w[1].at);
                assert_eq!(w[1].rtt, newest.map(|&(_, r)| r), "{seed}: {:?}", w[1].at);
            }
        }
    }

    /// Item 45, seeds 1-5: I1's NACKs (reordering) lower nothing, and it delivers 3.5 Mbit/s
    /// or more from 20 s on; A and E2 still decrease within 3 s of the buffer's first drop
    /// (their NACKs come with the browser losing, 8-10%, and the RTT up).
    #[test]
    fn test_item_45_nacks_count_only_corroborated() {
        for seed in 1..=5 {
            let s = current(&scenario("I1", 60), seed).summary(4_000_000, None);
            assert_eq!(s.decreases, 0, "{s:?}");
            assert!(s.decrease_signals.is_empty(), "{s:?}");
            assert!(s.goodput_after_20 >= 3_500_000.0, "{s:?}");
            for name in ["A", "E2"] {
                let s = current(&scenario(name, 60), seed).summary(4_000_000, None);
                assert!(
                    s.overflow_reaction.is_none_or(|d| d <= 3 * S),
                    "{name}: {s:?}"
                );
            }
        }
    }

    fn ramped(sc: &Scenario, limits: StartRamp, seed: u64) -> Outcome {
        let model = Model::default();
        let mut control =
            Current::with_start_ramp(model.ceiling_bps, Tuning::before_fast_start(), limits);
        run(sc, &mut control, &model, DEFAULT_PACER_FACTOR, seed)
    }

    /// The streamer as at item 50: no IDR before the browser's PLI.
    fn item_50(scenario: &Scenario, seed: u64) -> Outcome {
        let model = Model::default();
        let mut control = Current::new(model.ceiling_bps, Tuning::item_50());
        run(scenario, &mut control, &model, DEFAULT_PACER_FACTOR, seed)
    }

    /// Item 50, the model: E2's first overflow costs nothing (the first decrease comes before the
    /// buffer drops, or what dropped is mended), 1.0-1.5 s (an IDR of its own soon after) or
    /// ~3.5-4.5 s (the browser's PLI): 72, 27 and 100 of 200 seeds, one of 5.5 s. The netem runs
    /// of 2026-12-17: 0, 1.0, 4.0 and 4.0 s.
    #[test]
    fn test_item_50_e2_stalls_for_nothing_or_for_the_browsers_3_s() {
        let sc = scenario("E2", 15);
        let (mut none, mut short, mut long) = (0, 0, 0);
        for seed in 1..=20 {
            let o = item_50(&sc, seed);
            let stall: Duration = o
                .summary(4_000_000, None)
                .stall_list
                .iter()
                .filter(|(at, _)| *at < 12 * S)
                .map(|&(_, l)| l)
                .sum();
            // No stall without a drop
            assert!(
                stall.is_zero() || o.drops.iter().any(|&at| at < 12 * S),
                "{seed}: {stall:?}"
            );
            none += u32::from(stall.is_zero());
            short += u32::from(stall >= S && stall <= 1_500 * MS);
            long += u32::from(stall >= 3 * S && stall <= 5 * S);
        }
        assert!(none >= 5 && long >= 8, "{none} {short} {long}");
        assert_eq!(none + short + long, 20, "{none} {short} {long}");
    }

    /// Item 50's climb held back through the controller's own ticks: at the controller's pace
    /// it changes nothing; at half of it over 1.8 Mbit/s the target takes twice as long there;
    /// with a gate it waits at 1.8 Mbit/s and then climbs as before.
    #[test]
    fn test_item_50_the_start_ramp_only_slows_the_first_climb() {
        for name in ["C", "E2", "J"] {
            for seed in 1..=3 {
                let sc = scenario(name, 40);
                let same = StartRamp {
                    slow: Some((
                        1_800_000.0,
                        Tuning::before_fast_start().first_increase_per_second,
                    )),
                    gate: None,
                };
                let (a, b) = (slow_start(&sc, seed), ramped(&sc, same, seed));
                assert_eq!(a.changes, b.changes, "{name} {seed}");
                assert_eq!(a.decoded_windows, b.decoded_windows, "{name} {seed}");
            }
        }
        let sc = scenario("C", 40);
        for seed in 1..=3 {
            let ceiling = |o: &Outcome| o.summary(4_000_000, None).ceiling_at.unwrap();
            let free = ceiling(&slow_start(&sc, seed));
            let slow = StartRamp {
                slow: Some((1_800_000.0, 0.03)),
                gate: None,
            };
            // 2.2 Mbit/s at 120 kbit/s a second instead of 240: ~9.2 s more
            let later = ceiling(&ramped(&sc, slow, seed)) - free;
            assert!(later >= 8 * S && later <= 11 * S, "{seed}: {later:?}");
            let gate = StartRamp {
                slow: None,
                gate: Some(RampGate {
                    at_bps: 1_800_000.0,
                    reports: 2,
                    rise: 30 * MS,
                }),
            };
            let o = ramped(&sc, gate, seed);
            let later = ceiling(&o) - free;
            assert!(later >= S && later <= 5 * S, "{seed}: {later:?}");
            // Never over the gate before two reports with an RTT since it got there
            let passed = o.changes.iter().find(|c| c.2 > 1_800_001).unwrap().0;
            let reports = o.rtts.iter().filter(|r| r.0 < passed).count();
            assert!(reports >= 3, "{seed}: {reports}");
        }
    }

    /// The first climb at the default 6 Mbit/s, P frames of 0.9 of the target (a game's): per seed,
    /// when the target got to 4.5 Mbit/s, the share dropped and the time stalled.
    fn first_climb(tuning: Tuning, link_bps: u32, model: &Model, seeds: u64) -> Vec<[f64; 3]> {
        let sc = Scenario {
            link: vec![(Duration::ZERO, link_bps)],
            ..scenario("C", 20)
        };
        let model = Model {
            ceiling_bps: 6_000_000,
            qp_ceiling_bps: 0.0,
            ..*model
        };
        over_seeds(seeds, |seed| {
            let mut control = Current::new(model.ceiling_bps, tuning);
            let o = run(&sc, &mut control, &model, DEFAULT_PACER_FACTOR, seed);
            let s = o.summary(model.ceiling_bps, None);
            let there = o.changes.iter().find(|c| c.2 >= 4_490_000);
            [
                there.map_or(f64::INFINITY, |c| c.0.as_secs_f64()),
                s.dropped_share * 100.0,
                s.stall_time.as_secs_f64(),
            ]
        })
    }

    fn mean_of(runs: &[[f64; 3]], i: usize) -> f64 {
        runs.iter().map(|r| r[i]).sum::<f64>() / runs.len() as f64
    }

    /// With room (and with a 300 ms RTT) the fast start gets to 4.5 Mbit/s 2 s earlier or more, and
    /// drops nothing.
    #[test]
    fn test_the_fast_start_is_faster_on_a_link_with_room() {
        for one_way in [50 * MS, 150 * MS] {
            let model = Model {
                one_way,
                ..Model::default()
            };
            let climb = |tuning| first_climb(tuning, 100_000_000, &model, 20);
            let now = climb(Tuning::default());
            let before = climb(Tuning::before_fast_start());
            let (a, b) = (mean_of(&now, 0), mean_of(&before, 0));
            assert!(a <= 8.5 && b - a >= 2.0, "{one_way:?}: {b} -> {a}");
            assert!(now.iter().all(|r| r[1] == 0.0 && r[2] == 0.0));
        }
    }

    /// What it costs a link that cannot carry it, the mean of links 0.5 Mbit/s apart (where a step
    /// meets one link's rate is chance): on 2-3 Mbit/s about 1.5 points more dropped and 0.4 s more
    /// stalled in the first 20 s (150 seeds, `examples/fast-start.rs --sweep --fill 0.9`), on 5-6
    /// nothing. A start at 4 Mbit/s would drop 26% on 2-3.
    #[test]
    fn test_what_the_fast_start_costs_a_weak_link() {
        let model = Model::default();
        let more = |links: [u32; 3]| {
            let of = |tuning: Tuning| {
                let all = links
                    .map(|bps| first_climb(tuning, bps, &model, 40))
                    .concat();
                [mean_of(&all, 1), mean_of(&all, 2)]
            };
            let (now, before) = (of(Tuning::default()), of(Tuning::before_fast_start()));
            [now[0] - before[0], now[1] - before[1]]
        };
        let [dropped, stalled] = more([2_000_000, 2_500_000, 3_000_000]);
        assert!(dropped <= 2.5 && stalled <= 1.0, "{dropped} {stalled}");
        let [dropped, stalled] = more([5_000_000, 5_500_000, 6_000_000]);
        assert!(dropped <= 0.3 && stalled <= 0.3, "{dropped} {stalled}");
    }

    /// A control that ran before: its clock is `by` ahead of the run's.
    struct Later {
        control: Current,
        by: Duration,
    }

    impl Control for Later {
        fn start_bps(&self) -> u32 {
            self.control.start_bps()
        }
        fn observe(&mut self, viewer: u32, sample: Sample) {
            let at = sample.at + self.by;
            self.control.observe(viewer, Sample { at, ..sample });
        }
        fn encoder_skipped(&mut self) {
            self.control.encoder_skipped();
        }
        fn tick(&mut self, now: Duration) -> TickOutcome {
            self.control.tick(now + self.by)
        }
        fn due_at(&self) -> Option<Duration> {
            let due = self.control.due_at();
            due.map(|at| at.saturating_sub(self.by))
        }
        fn retry(&mut self, now: Duration) -> Option<u32> {
            self.control.retry(now + self.by)
        }
        fn keyframe_boost(&self) -> bool {
            self.control.keyframe_boost()
        }
        fn proactive_idr(&self) -> Option<proactive_idr::Rule> {
            self.control.proactive_idr()
        }
    }

    /// Everyone leaves a stream at 6 Mbit/s and someone comes back 31 s later on a link of 2.5
    /// Mbit/s: the drop and the stalls of their first 20 s with the rate kept and with it starting
    /// over (`EmptyRoom`).
    #[test]
    fn test_coming_back_on_a_weak_link_after_the_rate_started_over() {
        let model = Model {
            ceiling_bps: 6_000_000,
            qp_ceiling_bps: 0.0,
            ..Model::default()
        };
        let weak = Scenario {
            link: vec![(Duration::ZERO, 2_500_000)],
            ..scenario("C", 20)
        };
        let back = |starts_over: bool| {
            let runs = over_seeds(40, |seed| {
                let mut control = Current::new(model.ceiling_bps, Tuning::default());
                let first = scenario("C", 20);
                run(&first, &mut control, &model, DEFAULT_PACER_FACTOR, seed);
                assert_eq!(control.start_bps(), 6_000_000);
                control.controller.forget(0);
                if starts_over {
                    control = Current::new(model.ceiling_bps, Tuning::default());
                }
                let by = 51 * S;
                let mut later = Later { control, by };
                let o = run(&weak, &mut later, &model, DEFAULT_PACER_FACTOR, seed + 1000);
                let s = o.summary(model.ceiling_bps, None);
                [0.0, s.dropped_share * 100.0, s.stall_time.as_secs_f64()]
            });
            [mean_of(&runs, 1), mean_of(&runs, 2)]
        };
        let (kept, over) = (back(false), back(true));
        println!("rate kept {kept:.1?}, started over {over:.1?} (% dropped, s stalled)");
        assert!(kept[0] >= 30.0, "{kept:?}");
        assert!(over[0] <= 6.0 && over[1] <= 5.0, "{over:?}");
    }

    /// Seeds 1-20 of a scenario with `rule` for the IDR before the PLI, a thread per seed.
    fn with_rule(sc: &Scenario, rule: Option<proactive_idr::Rule>) -> Vec<Outcome> {
        std::thread::scope(|scope| {
            let runs: Vec<_> = (1..=20)
                .map(|seed| {
                    scope.spawn(move || {
                        let model = Model::default();
                        let tuning = Tuning {
                            proactive_idr: rule,
                            ..Tuning::default()
                        };
                        let mut control = Current::new(model.ceiling_bps, tuning);
                        run(sc, &mut control, &model, DEFAULT_PACER_FACTOR, seed)
                    })
                })
                .collect();
            runs.into_iter().map(|r| r.join().expect("a run")).collect()
        })
    }

    /// Each run's stalls of 1 s or more that start in the first 12 s, shortest first.
    fn first_stalls(runs: &[Outcome]) -> Vec<Duration> {
        let mut stalls: Vec<Duration> = runs
            .iter()
            .map(|o| {
                let s = o.summary(4_000_000, None);
                let first = s.stall_list.iter().filter(|(at, _)| *at < 12 * S);
                first.map(|&(_, l)| l).sum()
            })
            .collect();
        stalls.sort();
        stalls
    }

    /// Item 51 on E2, 20 seeds: the median stall at most 2 s, its p90 (the 18th) at most 3 s (4
    /// without); the IDRs asked for with the picture broken but in seeds 2, 7, 8, 14, 16 and 17 (it
    /// had just been mended; 2 and 8 at a loss of 10%), 1 s or more after the last one, once in 5
    /// s.
    #[test]
    fn test_item_51_e2_stalls_less() {
        let rule = proactive_idr::Rule::default();
        let sc = scenario("E2", 20);
        let runs = with_rule(&sc, Some(rule));
        let stalls = first_stalls(&runs);
        assert!(stalls[9] + stalls[10] <= 4 * S, "{stalls:?}");
        assert!(stalls[17] <= 3 * S, "{stalls:?}");
        let asked: usize = runs.iter().map(|o| o.proactive_idrs.len()).sum();
        assert!(asked >= 8, "{asked}");
        // (how many are asked, and how many for nothing: over 200 seeds, below)
        for o in &runs {
            for p in &o.proactive_idrs {
                let before = o.idr_log.iter().rfind(|(t, _)| *t < p.at).unwrap().0;
                let served = o.idr_log.iter().find(|(t, _)| *t >= p.at).unwrap().0;
                assert!(p.at - before >= S, "{p:?} after {before:?}");
                assert!(served - p.at <= 50 * MS, "{p:?} at {served:?}");
            }
            let gaps = o.proactive_idrs.windows(2);
            assert!(gaps.map(|w| w[1].at - w[0].at).all(|g| g >= rule.cooldown));
        }
    }

    /// Item 51, 20 seeds: never where the link has room (random, bursty or no loss, reordering,
    /// slots), and there nothing changes.
    #[test]
    fn test_item_51_never_asks_on_a_link_with_room() {
        for name in ["C", "G", "I1", "J", "F", "I2"] {
            let sc = scenario(name, 30);
            let with = with_rule(&sc, Some(proactive_idr::Rule::default()));
            let without = with_rule(&sc, None);
            for (a, b) in with.iter().zip(&without) {
                assert!(
                    a.proactive_idrs.is_empty(),
                    "{name}: {:?}",
                    a.proactive_idrs
                );
                assert_eq!(a.decoded_windows, b.decoded_windows, "{name}");
            }
        }
    }

    /// Item 51, 20 seeds: A and H drop at most 0.06 points more of their bytes in the mean.
    #[test]
    fn test_item_51_drops_no_more() {
        for name in ["A", "H"] {
            let sc = Scenario::by_name(name).unwrap();
            let share = |runs: &[Outcome]| {
                let of = |o: &Outcome| o.dropped_bytes as f64 * 100.0 / o.sent_bytes as f64;
                runs.iter().map(of).sum::<f64>() / runs.len() as f64
            };
            let with = share(&with_rule(&sc, Some(proactive_idr::Rule::default())));
            let without = share(&with_rule(&sc, None));
            assert!(with - without <= 0.06, "{name}: {without} -> {with}");
        }
    }

    /// Item 52's corrections: at the 4 Mbit/s target the encoder sends what the recorded one did
    /// (3.4-3.9 Mbit/s without the IDRs) with ~107 KB IDRs, ~78 KB at the floor.
    #[test]
    fn test_item_52_the_encoder_makes_what_was_recorded() {
        let sent = |model: &Model, bps: u32| {
            let sc = scenario("C", 20);
            let o = run(&sc, &mut Fixed(bps), model, DEFAULT_PACER_FACTOR, 1);
            let mut late: Vec<f64> = o.seconds[8..].iter().map(|s| s.sent_bps).collect();
            late.sort_by(f64::total_cmp);
            // The median second has no IDR
            late[late.len() / 2]
        };
        let corrected = Model::default();
        assert!((3_400_000.0..3_900_000.0).contains(&sent(&corrected, 4_000_000)));
        assert!(sent(&corrected.before_item_52(), 4_000_000) > 4_000_000.0);
        let idr = |bps: u32| {
            let sc = scenario("C", 10);
            let mut control = Fixed(bps);
            let mut sim = Sim::new(&sc, &mut control, &corrected, DEFAULT_PACER_FACTOR, 1);
            sim.produce(true, Duration::ZERO);
            let nals = sim.events.iter().find_map(|q| match &q.ev {
                Ev::Publish(nals) => Some(nals.iter().map(|n| n.bytes).sum::<usize>()),
                _ => None,
            });
            nals.expect("an IDR")
        };
        assert!((70_000..87_000).contains(&idr(1_500_000)));
        assert!((96_000..118_000).contains(&idr(4_000_000)));
    }

    /// E (1.5 Mbit/s) stays over: the floor's 1.5 Mbit/s through the pacer's 1.3 x is more than
    /// the link. Expected until a lower floor (the backpressure already sends what the pacer
    /// allows) or a resolution ladder.
    #[test]
    fn test_e_is_under_what_the_floor_sends() {
        let s = current(&scenario("E", 60), 1).summary(4_000_000, None);
        assert!(s.queue_over_80_after_20 > 30 * S, "{s:?}");
        assert_eq!(s.target_after_20, (1_500_000, 1_500_000));
    }
}
