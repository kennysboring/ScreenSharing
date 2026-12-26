//! What one viewer's link is doing, from the sender's side: the browser's NACKs and receiver
//! reports (read by the keyframe forwarder, see `keyframe`), and the packets that actually left,
//! new or resent (counted by [`ResendCounter`] on the wire side of the NACK responder).
//!
//! webrtc-rs does not provide these: its RTCP stats hook is never called (rtc 0.21.1), and it
//! counts retransmissions only on an RTX stream, while its NACK responder resends on the
//! original one. Nothing here holds an address.

use rtc::{
    interceptor::{Interceptor, Packet, StreamInfo, TaggedPacket},
    rtcp::{
        self, receiver_report::ReceiverReport,
        transport_feedbacks::transport_layer_nack::TransportLayerNack,
    },
    sansio::Protocol,
    shared::error::Error,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Interceptor slot of [`ResendCounter`]: below the NACK responder (4_000), so it sees the
/// retransmissions, and the sender reports (11_000), on their way out. Slot 3_000 (the library's
/// pacer) is not used.
pub const RESEND_COUNTER_SLOT: usize = 3_500;

/// RTP clock rate of the video (H.264), for the receiver reports' jitter.
const VIDEO_CLOCK_RATE: u32 = 90_000;

/// A sequence number asked for again within this long counts once in the unique NACK count:
/// the browser repeats a NACK until the packet arrives (about every RTT).
pub const UNIQUE_NACK_WINDOW: Duration = Duration::from_secs(1);

/// A receiver report's view of the link, when it came.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReportSample {
    pub at: Instant,
    /// Lost since the previous report, 0..=1 (as the receiver counts: retransmissions can make
    /// it read low, and reordering high)
    pub fraction_lost: f64,
    pub jitter: Duration,
    /// From the report's echo of our last sender report; `None` before the browser got one
    pub rtt: Option<Duration>,
    /// The extended highest sequence number received, and the packets lost in all (24-bit
    /// signed, as the report carries it): between two reports, the packets that got through
    pub highest_seq: u32,
    pub total_lost: i64,
    /// The sender report it echoes (its LSR field, 0 for none)
    pub sender_report: u32,
    /// Resends refused as too old so far when it came ([`LinkCounters::denied_age`])
    pub denied_age: u64,
}

/// The report's cumulative loss, a 24-bit signed count.
pub fn total_lost(field: u32) -> i64 {
    i64::from(((field << 8) as i32) >> 8)
}

/// Cumulative counts for one session since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LinkCounters {
    /// NACK messages received
    pub nacks: u64,
    /// Packets those NACKs asked for
    pub packets_asked: u64,
    /// The same, each sequence number once per [`UNIQUE_NACK_WINDOW`]
    pub packets_asked_unique: u64,
    /// New RTP packets that left, and their payload bytes
    pub packets_sent: u64,
    pub bytes_sent: u64,
    /// Retransmissions that left
    pub packets_resent: u64,
    pub bytes_resent: u64,
    /// Packets asked for again that the NACK responder did not resend (see `nack_responder`):
    /// sent over a second ago (or no longer held), before the start of the latest keyframe,
    /// resent too recently (within the RTT, at least 100 ms), or over the resend budget
    pub denied_age: u64,
    pub denied_keyframe: u64,
    pub denied_interval: u64,
    pub denied_budget: u64,
    /// When the latest one was refused as too old
    pub denied_age_at: Option<Instant>,
    /// PLIs and FIRs received
    pub keyframe_requests: u64,
    /// When the session subscribed to the frames (its second 0)
    pub subscribed_at: Option<Instant>,
    /// Receiver reports received (a new one shows as a change)
    pub reports: u64,
    /// IDRs that started leaving (a new one shows as a change): the rate controller leaves a
    /// second with an IDR out of its application-limited test
    pub keyframes_sent: u64,
    /// Payload bytes of the keyframes' packets that left (their whole access units: SPS, PPS
    /// and the IDR slices): the controller's climb cap leaves them out of the rate sent
    pub keyframe_bytes_sent: u64,
    pub last_report: Option<ReportSample>,
    /// The ones before it, the newest first: two or more can come between two of the
    /// controller's samples, and each says something of its own ([`sample_between`])
    pub earlier_reports: [Option<ReportSample>; EARLIER_REPORTS],
}

/// With the last one, the reports a session keeps: the controller samples every second, and a
/// browser can send 5 of them in it (one on Android, 2026-12-23: with 4 kept, the RTT, which only
/// the first report to echo a sender report brings, was lost in 129 of 226 seconds). Twice that and
/// more, for a late tick.
const EARLIER_REPORTS: usize = 11;

impl LinkCounters {
    /// The latest receiver reports, the newest first.
    pub fn latest_reports(&self) -> impl Iterator<Item = ReportSample> {
        let earlier = self.earlier_reports.into_iter().flatten();
        self.last_report.into_iter().chain(earlier)
    }

    /// A new receiver report came.
    pub fn add_report(&mut self, report: ReportSample) {
        self.reports += 1;
        self.earlier_reports.rotate_right(1);
        self.earlier_reports[0] = self.last_report.replace(report);
    }
}

/// Shared by the session's interceptors and the session. Locked only to copy or bump numbers.
pub type SharedLink = Arc<Mutex<LinkCounters>>;

/// Runs `f` on the counters; a poisoned lock (a panic elsewhere) only loses the update.
pub fn update(link: &SharedLink, f: impl FnOnce(&mut LinkCounters)) {
    if let Ok(mut counters) = link.lock() {
        f(&mut counters);
    }
}

/// A copy of the counters now.
pub fn snapshot(link: &SharedLink) -> LinkCounters {
    link.lock().map(|c| *c).unwrap_or_default()
}

/// How many packets a NACK asks for: each pair names one packet and up to 16 after it.
pub fn packets_asked(nack: &TransportLayerNack) -> u64 {
    nack.nacks
        .iter()
        .map(|pair| 1 + u64::from(pair.lost_packets.count_ones()))
        .sum()
}

/// The NTP time of `t`: seconds in the high 32 bits, their fraction in the low ones.
pub fn ntp(t: SystemTime) -> u64 {
    let since_unix = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    // NTP counts from 1900: 2_208_988_800 s before the Unix epoch
    let seconds = since_unix.as_secs() + 2_208_988_800;
    let fraction = (u64::from(since_unix.subsec_nanos()) << 32) / 1_000_000_000;
    (seconds << 32) | fraction
}

/// The middle 32 bits of the NTP time of `t`, the unit of a report's LSR (1/65536 s).
pub fn ntp_middle(t: SystemTime) -> u32 {
    (ntp(t) >> 16) as u32
}

/// RTT from a reception report (RFC 3550 6.4.1): now − LSR − DLSR, all in 1/65536 s. `None`
/// without a sender report to echo (LSR 0), or if the result is negative or over a minute
/// (clock trouble rather than a path).
pub fn rtt(now_middle: u32, last_sender_report: u32, delay: u32) -> Option<Duration> {
    if last_sender_report == 0 {
        return None;
    }
    let units = now_middle
        .wrapping_sub(last_sender_report)
        .wrapping_sub(delay);
    if units > 60 * 65_536 {
        return None;
    }
    Some(Duration::from_secs_f64(f64::from(units) / 65_536.0))
}

/// A receiver report's jitter (RTP timestamp units) as time.
pub fn jitter(units: u32) -> Duration {
    Duration::from_secs_f64(f64::from(units) / f64::from(VIDEO_CLOCK_RATE))
}

/// Takes what the RTCP in `packets` says about the video stream, `video_ssrc`: its NACKs and its
/// blocks of the receiver reports. What it says about any other stream of the session is left
/// out: the rate controller, the resend interval and the backpressure follow the video alone.
/// The sender report times are the wall clock, as our sender reports use (see `sender_report`;
/// `now` for when).
pub fn record_rtcp(
    link: &SharedLink,
    video_ssrc: u32,
    unique: &mut UniqueNacks,
    packets: &[Box<dyn rtcp::Packet>],
    now: Instant,
) {
    for packet in packets {
        let packet = packet.as_any();
        if let Some(nack) = packet.downcast_ref::<TransportLayerNack>() {
            if nack.media_ssrc != video_ssrc {
                continue;
            }
            let asked = packets_asked(nack);
            let fresh = unique.count(nack, now);
            update(link, |c| {
                c.nacks += 1;
                c.packets_asked += asked;
                c.packets_asked_unique += fresh;
            });
        } else if let Some(report) = packet.downcast_ref::<ReceiverReport>()
            // One block per stream received, in any order, or in reports of their own
            && let Some(block) = report.reports.iter().find(|b| b.ssrc == video_ssrc)
        {
            let measured = rtt(
                ntp_middle(SystemTime::now()),
                block.last_sender_report,
                block.delay,
            );
            update(link, |c| {
                // A report that echoes the same sender report as the one before measures the
                // same way out again: the same RTT, not a second one (the browser reports every
                // 0.5-1.5 s, webrtc-rs sends a sender report every second)
                let repeat = c
                    .last_report
                    .is_some_and(|r| r.sender_report == block.last_sender_report);
                c.add_report(ReportSample {
                    at: now,
                    fraction_lost: f64::from(block.fraction_lost) / 256.0,
                    jitter: jitter(block.jitter),
                    rtt: measured.filter(|_| !repeat),
                    highest_seq: block.last_sequence_number,
                    total_lost: total_lost(block.total_lost),
                    sender_report: block.last_sender_report,
                    denied_age: c.denied_age,
                });
            });
        }
    }
}

/// The sequence numbers NACKed in the last [`UNIQUE_NACK_WINDOW`], to count each once.
#[derive(Debug, Default)]
pub struct UniqueNacks {
    asked: HashMap<u16, Instant>,
}

impl UniqueNacks {
    /// How many of the packets `nack` asks for were not asked for in the window before `now`.
    pub fn count(&mut self, nack: &TransportLayerNack, now: Instant) -> u64 {
        self.asked
            .retain(|_, at| now.saturating_duration_since(*at) < UNIQUE_NACK_WINDOW);
        let mut fresh = 0;
        for pair in &nack.nacks {
            for seq in pair.packet_list() {
                if self.asked.insert(seq, now).is_none() {
                    fresh += 1;
                }
            }
        }
        fresh
    }
}

/// Counts the video stream's RTP packets that leave, telling new ones from retransmissions by
/// sequence number (a packet not newer than the newest sent is a resend). Only the video's: the
/// rate controller takes them as what the encoder sent, and compares them with the reports about
/// the video. Passes everything through.
pub struct ResendCounter {
    link: SharedLink,
    video_ssrc: u32,
    newest: Option<u16>,
    /// The RTP timestamp of the access unit being sent, and whether it is a keyframe's
    unit: Option<(u32, bool)>,
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl ResendCounter {
    pub fn new(link: SharedLink, video_ssrc: u32) -> Self {
        Self {
            link,
            video_ssrc,
            newest: None,
            unit: None,
            read_queue: VecDeque::new(),
            write_queue: VecDeque::new(),
        }
    }
}

/// Whether an RTP payload of H.264 (RFC 6184) starts an IDR slice: a single NAL of type 5, or
/// the first fragment (FU-A, start bit) of one. The SPS and PPS before it (a STAP-A) are not
/// counted, so one IDR counts once.
pub fn starts_idr(payload: &[u8]) -> bool {
    match payload {
        [header, ..] if header & 0x1f == 5 => true,
        [indicator, fu_header, ..] if indicator & 0x1f == 28 => {
            fu_header & 0x80 != 0 && fu_header & 0x1f == 5
        }
        _ => false,
    }
}

/// Whether an RTP payload of H.264 carries an SPS (a single NAL, the first in a STAP-A, or the
/// first fragment of one) or starts an IDR slice: a packet of a keyframe's access unit.
pub fn keyframe_packet(payload: &[u8]) -> bool {
    let sps = match payload {
        [header, ..] if header & 0x1f == 7 => true,
        // STAP-A: the indicator, then a 16-bit size, then the first NAL's header
        [indicator, _, _, first, ..] if indicator & 0x1f == 24 => first & 0x1f == 7,
        [indicator, fu_header, ..] if indicator & 0x1f == 28 => {
            fu_header & 0x80 != 0 && fu_header & 0x1f == 7
        }
        _ => false,
    };
    sps || starts_idr(payload)
}

/// Whether `seq` is after `newest`, with wraparound (RFC 3550 A.1).
fn is_newer(seq: u16, newest: u16) -> bool {
    let ahead = seq.wrapping_sub(newest);
    ahead != 0 && ahead < 0x8000
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for ResendCounter {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtp(packet) = &msg.message.packet
            && packet.header.ssrc == self.video_ssrc
        {
            let seq = packet.header.sequence_number;
            if self.newest.is_none_or(|newest| is_newer(seq, newest)) {
                self.newest = Some(seq);
                let bytes = packet.payload.len() as u64;
                let idr = starts_idr(&packet.payload);
                // A keyframe's access unit: every packet with its timestamp, from the first
                // one that shows it (the STAP-A with the SPS comes first)
                let timestamp = packet.header.timestamp;
                let unit = self.unit.get_or_insert((timestamp, false));
                if unit.0 != timestamp {
                    *unit = (timestamp, false);
                }
                unit.1 |= keyframe_packet(&packet.payload);
                let keyframe_bytes = if unit.1 { bytes } else { 0 };
                update(&self.link, |c| {
                    c.packets_sent += 1;
                    c.bytes_sent += bytes;
                    c.keyframes_sent += u64::from(idr);
                    c.keyframe_bytes_sent += keyframe_bytes;
                });
            } else {
                let bytes = packet.payload.len() as u64;
                update(&self.link, |c| {
                    c.packets_resent += 1;
                    c.bytes_resent += bytes;
                });
            }
        }
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }
}

impl Interceptor for ResendCounter {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

/// The rate controller's sample for the interval between two snapshots of a session's
/// counters, at `at` on the controller's clock, which started at `clock`. The report fields only
/// when a new report came, and from every report that did (`Sample::with_reports`): until
/// 2026-12-17 only from the last, and a report that echoes the same sender report as the one
/// before (no RTT) hid the RTT that one brought.
pub fn sample_between(
    previous: &LinkCounters,
    now: &LinkCounters,
    at: Duration,
    clock: Instant,
) -> crate::rate_adapt::Sample {
    let point = |r: ReportSample| crate::rate_adapt::ReportPoint {
        at: r.at.saturating_duration_since(clock),
        rtt: r.rtt,
        jitter: r.jitter,
        fraction_lost: r.fraction_lost,
        highest: r.highest_seq,
        total_lost: r.total_lost,
    };
    let count = now.reports.saturating_sub(previous.reports);
    let mut reports: Vec<_> = now
        .latest_reports()
        .take(usize::try_from(count).unwrap_or(usize::MAX))
        .map(point)
        .collect();
    reports.reverse();
    crate::rate_adapt::Sample {
        at,
        packets_sent: now.packets_sent.saturating_sub(previous.packets_sent),
        bytes_sent: now.bytes_sent.saturating_sub(previous.bytes_sent),
        packets_asked: now
            .packets_asked_unique
            .saturating_sub(previous.packets_asked_unique),
        keyframe: now.keyframes_sent != previous.keyframes_sent,
        keyframe_bytes: now
            .keyframe_bytes_sent
            .saturating_sub(previous.keyframe_bytes_sent),
        ..Default::default()
    }
    .with_reports(previous.last_report.map(point), &reports, count as u32)
}

/// The counters as the proactive IDR's rule reads them (see `proactive_idr`), on the clock that
/// started at `clock`. `None` before the session subscribed.
pub fn proactive_totals(
    c: &LinkCounters,
    clock: Instant,
) -> Option<streamer_client::proactive_idr::Totals> {
    let since = |t: Instant| t.saturating_duration_since(clock);
    Some(streamer_client::proactive_idr::Totals {
        started: since(c.subscribed_at?),
        keyframe_requests: c.keyframe_requests,
        too_old: c.denied_age,
        too_old_at: c.denied_age_at.map(since).unwrap_or_default(),
        report: c
            .last_report
            .map(|r| streamer_client::proactive_idr::ReportTotals {
                at: since(r.at),
                number: c.reports,
                highest: r.highest_seq,
                lost: r.total_lost,
                too_old: r.denied_age,
            }),
    })
}

/// The session's link line: cumulative NACK and resend counts, and the latest receiver report.
pub fn link_line(c: &LinkCounters) -> String {
    let report = match c.last_report {
        Some(r) => format!(
            "RR loss {:.1}%, jitter {:.1} ms, RTT {}",
            r.fraction_lost * 100.0,
            r.jitter.as_secs_f64() * 1000.0,
            r.rtt
                .map_or("-".to_owned(), |rtt| format!("{} ms", rtt.as_millis()))
        ),
        None => "RR none yet".to_owned(),
    };
    // The denials go last, after the report: older readers of this line stop before them
    format!(
        "video: retransmission: {} NACKs ({} packets asked, {} unique), {} resent ({} KB) of {} \
         sent | {report} | not resent: {} too old, {} before the keyframe, {} too soon, {} over \
         budget",
        c.nacks,
        c.packets_asked,
        c.packets_asked_unique,
        c.packets_resent,
        c.bytes_resent / 1000,
        c.packets_sent,
        c.denied_age,
        c.denied_keyframe,
        c.denied_interval,
        c.denied_budget
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::{
        interceptor::AttributedPacket,
        rtcp::{
            reception_report::ReceptionReport, transport_feedbacks::transport_layer_nack::NackPair,
        },
        rtp,
    };

    /// The streams' SSRCs in these tests
    const VIDEO: u32 = 2;
    const AUDIO: u32 = 3;

    fn nack(pairs: &[(u16, u16)]) -> Box<dyn rtcp::Packet> {
        nack_for(VIDEO, pairs)
    }

    fn nack_for(media_ssrc: u32, pairs: &[(u16, u16)]) -> Box<dyn rtcp::Packet> {
        Box::new(TransportLayerNack {
            sender_ssrc: 1,
            media_ssrc,
            nacks: pairs
                .iter()
                .map(|&(packet_id, lost_packets)| NackPair {
                    packet_id,
                    lost_packets,
                })
                .collect(),
        })
    }

    #[test]
    fn test_packets_asked_counts_the_pair_and_its_bitmap() {
        let packet = nack(&[(100, 0), (200, 0b101)]);
        let nack = packet
            .as_any()
            .downcast_ref::<TransportLayerNack>()
            .unwrap();
        assert_eq!(packets_asked(nack), 1 + 3);
    }

    #[test]
    fn test_rtt_is_now_minus_lsr_minus_dlsr() {
        // 0.5 s since our sender report, 0.4 s of it held by the browser: 100 ms on the path
        let lsr = 1_000_000;
        let now = lsr + 65_536 / 2;
        let dlsr = 65_536 * 4 / 10;
        let rtt = rtt(now, lsr, dlsr).expect("an RTT");
        assert!((rtt.as_secs_f64() - 0.1).abs() < 0.001, "{rtt:?}");
        assert_eq!(super::rtt(now, 0, dlsr), None, "no sender report echoed");
        assert_eq!(super::rtt(lsr, lsr, dlsr), None, "negative");
    }

    #[test]
    fn test_ntp_middle_is_the_ntp_seconds_low_half_and_fraction_high_half() {
        let t = UNIX_EPOCH + Duration::from_millis(1_500);
        // NTP seconds 2_208_988_801, fraction 0.5
        let expected = ((2_208_988_801u64 & 0xffff) << 16) as u32 | 0x8000;
        assert_eq!(ntp_middle(t), expected);
    }

    #[test]
    fn test_jitter_is_in_90_khz_units() {
        assert_eq!(jitter(900), Duration::from_millis(10));
    }

    #[test]
    fn test_record_rtcp_counts_nacks_and_keeps_the_last_report() {
        let link = SharedLink::default();
        let report = Box::new(ReceiverReport {
            ssrc: 1,
            reports: vec![ReceptionReport {
                ssrc: 2,
                fraction_lost: 64,
                jitter: 450,
                ..Default::default()
            }],
            ..Default::default()
        });
        let now = Instant::now();
        record_rtcp(
            &link,
            VIDEO,
            &mut UniqueNacks::default(),
            &[report, nack(&[(5, 1)])],
            now,
        );
        let c = snapshot(&link);
        assert_eq!(
            (c.nacks, c.packets_asked, c.packets_asked_unique),
            (1, 2, 2)
        );
        assert_eq!(c.reports, 1);
        let r = c.last_report.expect("a report");
        assert_eq!(r.at, now);
        assert!((r.fraction_lost - 0.25).abs() < 1e-9);
        assert_eq!(r.jitter, Duration::from_millis(5));
        assert_eq!(r.rtt, None, "the report echoes no sender report");
    }

    /// A report block per stream, with values that tell them apart: the video's says 25% lost,
    /// 5 ms of jitter and an RTT of 100 ms, the audio's 50%, 40 ms and 900 ms.
    fn block(ssrc: u32) -> ReceptionReport {
        let (fraction_lost, jitter, rtt_units, last_sequence_number, total_lost) = if ssrc == VIDEO
        {
            (64, 450, 6_554, 1_000, 7)
        } else {
            (128, 3_600, 58_982, 50, 90)
        };
        ReceptionReport {
            ssrc,
            fraction_lost,
            jitter,
            last_sender_report: ntp_middle(SystemTime::now()).wrapping_sub(rtt_units),
            last_sequence_number,
            total_lost,
            ..Default::default()
        }
    }

    fn report(ssrcs: &[u32]) -> Box<dyn rtcp::Packet> {
        Box::new(ReceiverReport {
            ssrc: 1,
            reports: ssrcs.iter().map(|&ssrc| block(ssrc)).collect(),
            ..Default::default()
        })
    }

    #[test]
    fn test_only_the_videos_report_block_is_recorded() {
        // Both blocks in either order, the video's alone, and one report for each stream
        for packets in [
            vec![report(&[VIDEO, AUDIO])],
            vec![report(&[AUDIO, VIDEO])],
            vec![report(&[VIDEO])],
            vec![report(&[VIDEO]), report(&[AUDIO])],
            vec![report(&[AUDIO]), report(&[VIDEO])],
        ] {
            let link = SharedLink::default();
            let now = Instant::now();
            record_rtcp(&link, VIDEO, &mut UniqueNacks::default(), &packets, now);
            let c = snapshot(&link);
            assert_eq!(c.reports, 1);
            let r = c.last_report.expect("the video's report");
            assert_eq!(r.at, now);
            assert!((r.fraction_lost - 0.25).abs() < 1e-9);
            assert_eq!(r.jitter, Duration::from_millis(5));
            assert_eq!((r.highest_seq, r.total_lost), (1_000, 7));
            let rtt = r.rtt.expect("an RTT");
            assert!(rtt >= Duration::from_millis(99) && rtt < Duration::from_millis(500));
        }
    }

    #[test]
    fn test_a_report_about_the_audio_alone_changes_nothing() {
        let link = SharedLink::default();
        let mut unique = UniqueNacks::default();
        let now = Instant::now();
        record_rtcp(&link, VIDEO, &mut unique, &[report(&[AUDIO])], now);
        assert_eq!(snapshot(&link).reports, 0);
        assert!(snapshot(&link).last_report.is_none());
        // After a video report, that one stays the last: the audio's does not refresh the time
        // the backpressure counts the session by, nor hide the RTT
        record_rtcp(&link, VIDEO, &mut unique, &[report(&[VIDEO])], now);
        let before = snapshot(&link).last_report;
        let later = now + Duration::from_secs(1);
        record_rtcp(&link, VIDEO, &mut unique, &[report(&[AUDIO])], later);
        assert_eq!(snapshot(&link).reports, 1);
        assert_eq!(snapshot(&link).last_report, before);
    }

    #[test]
    fn test_only_the_videos_nacks_are_counted() {
        let link = SharedLink::default();
        let mut unique = UniqueNacks::default();
        let now = Instant::now();
        // The same sequence numbers in both streams: the audio's do not make the video's repeats
        record_rtcp(
            &link,
            VIDEO,
            &mut unique,
            &[nack_for(AUDIO, &[(5, 0b11)])],
            now,
        );
        let c = snapshot(&link);
        assert_eq!(
            (c.nacks, c.packets_asked, c.packets_asked_unique),
            (0, 0, 0)
        );
        record_rtcp(
            &link,
            VIDEO,
            &mut unique,
            &[nack_for(AUDIO, &[(5, 1)]), nack(&[(5, 1)])],
            now,
        );
        let c = snapshot(&link);
        assert_eq!(
            (c.nacks, c.packets_asked, c.packets_asked_unique),
            (1, 2, 2)
        );
    }

    fn rtp_packet(seq: u16, payload: usize) -> TaggedPacket {
        let mut packet = rtp::Packet::default();
        packet.header.ssrc = VIDEO;
        packet.header.sequence_number = seq;
        packet.payload = vec![0u8; payload].into();
        TaggedPacket {
            now: Instant::now(),
            transport: Default::default(),
            message: AttributedPacket::from(Packet::Rtp(packet)),
        }
    }

    #[test]
    fn test_resend_counter_tells_resends_by_sequence_number() {
        let link = SharedLink::default();
        let mut counter = ResendCounter::new(Arc::clone(&link), VIDEO);
        // New packets across the wraparound, then two resends of older ones
        for seq in [65_534, 65_535, 0, 1] {
            counter.handle_write(rtp_packet(seq, 1000)).unwrap();
        }
        counter.handle_write(rtp_packet(65_535, 1200)).unwrap();
        counter.handle_write(rtp_packet(1, 800)).unwrap();
        let c = snapshot(&link);
        assert_eq!(
            (
                c.packets_sent,
                c.bytes_sent,
                c.packets_resent,
                c.bytes_resent
            ),
            (4, 4000, 2, 2000)
        );
        // Everything goes on
        assert_eq!(std::iter::from_fn(|| counter.poll_write()).count(), 6);
    }

    #[test]
    fn test_resend_counter_counts_only_the_video() {
        let link = SharedLink::default();
        let mut counter = ResendCounter::new(Arc::clone(&link), VIDEO);
        let audio = |seq: u16, first: u8| {
            let mut tagged = rtp_packet(seq, 240);
            if let Packet::Rtp(packet) = &mut tagged.message.packet {
                packet.header.ssrc = AUDIO;
                // Opus bytes can look like an IDR's (0x65)
                packet.payload = vec![first; 240].into();
            }
            tagged
        };
        // Audio before any video: nothing was sent, as far as the rate controller goes
        counter.handle_write(audio(900, 0x65)).unwrap();
        assert_eq!(snapshot(&link), LinkCounters::default());
        // Between the video's packets, with numbers that would make those look like resends
        counter.handle_write(rtp_packet(1, 1000)).unwrap();
        counter.handle_write(audio(901, 0x65)).unwrap();
        counter.handle_write(rtp_packet(2, 1000)).unwrap();
        counter.handle_write(audio(900, 0x65)).unwrap();
        let c = snapshot(&link);
        assert_eq!(
            (
                c.packets_sent,
                c.bytes_sent,
                c.packets_resent,
                c.bytes_resent,
                c.keyframes_sent,
                c.keyframe_bytes_sent
            ),
            (2, 2000, 0, 0, 0, 0)
        );
        // Everything goes on, the audio too
        assert_eq!(std::iter::from_fn(|| counter.poll_write()).count(), 5);
    }

    #[test]
    fn test_keyframe_packets_are_recognised() {
        assert!(keyframe_packet(&[0x67, 0x42]), "a single SPS");
        assert!(
            keyframe_packet(&[0x78, 0x00, 0x04, 0x67]),
            "STAP-A, SPS first"
        );
        assert!(keyframe_packet(&[0x65, 0x88]), "a single IDR slice");
        assert!(keyframe_packet(&[0x7c, 0x85]), "FU-A start of an IDR");
        assert!(!keyframe_packet(&[0x7c, 0x45]), "FU-A end of an IDR");
        assert!(
            !keyframe_packet(&[0x78, 0x00, 0x04, 0x68]),
            "STAP-A, PPS first"
        );
        assert!(!keyframe_packet(&[0x41, 0x9a]), "a P slice");
        assert!(!keyframe_packet(&[]));
    }

    #[test]
    fn test_resend_counter_counts_the_keyframes_access_unit_bytes() {
        let link = SharedLink::default();
        let mut counter = ResendCounter::new(Arc::clone(&link), VIDEO);
        let packet = |seq: u16, timestamp: u32, payload: Vec<u8>| {
            let mut p = rtp::Packet::default();
            p.header.ssrc = VIDEO;
            p.header.sequence_number = seq;
            p.header.timestamp = timestamp;
            p.payload = payload.into();
            TaggedPacket {
                now: Instant::now(),
                transport: Default::default(),
                message: AttributedPacket::from(Packet::Rtp(p)),
            }
        };
        let filled = |head: &[u8], len: usize| {
            let mut v = head.to_vec();
            v.resize(len, 0x88);
            v
        };
        // A P frame (100 B), the keyframe's unit: STAP-A with SPS and PPS (20 B), the IDR in
        // two FU-A fragments (1000 B, 500 B), then a P frame (300 B) and its resend
        for p in [
            packet(1, 3000, filled(&[0x41], 100)),
            packet(2, 6000, filled(&[0x78, 0x00, 0x04, 0x67], 20)),
            packet(3, 6000, filled(&[0x7c, 0x85], 1000)),
            packet(4, 6000, filled(&[0x7c, 0x45], 500)),
            packet(5, 9000, filled(&[0x41], 300)),
            packet(3, 6000, filled(&[0x7c, 0x85], 1000)),
        ] {
            counter.handle_write(p).unwrap();
        }
        let c = snapshot(&link);
        assert_eq!(c.bytes_sent, 1920);
        assert_eq!(c.keyframes_sent, 1);
        assert_eq!(
            c.keyframe_bytes_sent, 1520,
            "SPS/PPS and the IDR, not the resend"
        );
        // The sample carries them
        let sample = sample_between(
            &LinkCounters::default(),
            &c,
            Duration::from_secs(1),
            Instant::now(),
        );
        assert_eq!((sample.bytes_sent, sample.keyframe_bytes), (1920, 1520));
    }

    #[test]
    fn test_starts_idr_on_a_single_nal_or_the_first_fragment() {
        assert!(starts_idr(&[0x65, 0x88]), "a single IDR slice");
        assert!(starts_idr(&[0x7c, 0x85, 0x88]), "FU-A, start, type 5");
        assert!(!starts_idr(&[0x7c, 0x05, 0x88]), "FU-A, a middle fragment");
        assert!(!starts_idr(&[0x7c, 0x45, 0x88]), "FU-A, the end fragment");
        assert!(!starts_idr(&[0x7c, 0x81, 0x88]), "FU-A of a P slice");
        assert!(
            !starts_idr(&[0x78, 0x00, 0x0f, 0x67]),
            "STAP-A with the SPS"
        );
        assert!(!starts_idr(&[0x41, 0x9a]), "a P slice");
        assert!(!starts_idr(&[]));
    }

    #[test]
    fn test_resend_counter_counts_idrs_once_and_not_their_resends() {
        let link = SharedLink::default();
        let mut counter = ResendCounter::new(Arc::clone(&link), VIDEO);
        let mut idr_start = rtp_packet(10, 0);
        if let Packet::Rtp(p) = &mut idr_start.message.packet {
            p.payload = vec![0x7c, 0x85, 0x88].into();
        }
        let resend = TaggedPacket {
            now: idr_start.now,
            transport: idr_start.transport,
            message: AttributedPacket::from(idr_start.message.packet.clone()),
        };
        counter.handle_write(idr_start).unwrap();
        counter.handle_write(rtp_packet(11, 100)).unwrap();
        counter.handle_write(resend).unwrap();
        assert_eq!(snapshot(&link).keyframes_sent, 1);
    }

    #[test]
    fn test_resend_counter_over_many_wraps() {
        // 200 000 packets (three wraps of the u16 sequence number), every 100th resent right
        // away and every 1 000th resent again 3 000 packets later, across a wrap when it falls so
        let link = SharedLink::default();
        let mut counter = ResendCounter::new(Arc::clone(&link), VIDEO);
        let (mut resends, mut late) = (0u64, 0u64);
        for n in 0u32..200_000 {
            let seq = n as u16;
            counter.handle_write(rtp_packet(seq, 1)).unwrap();
            if n % 100 == 0 {
                counter.handle_write(rtp_packet(seq, 1)).unwrap();
                resends += 1;
            }
            if n >= 3_000 && n % 1_000 == 0 {
                counter
                    .handle_write(rtp_packet((n - 3_000) as u16, 1))
                    .unwrap();
                late += 1;
            }
            while counter.poll_write().is_some() {}
        }
        let c = snapshot(&link);
        assert_eq!(c.packets_sent, 200_000);
        assert_eq!(c.packets_resent, resends + late);
    }

    #[test]
    fn test_resend_counter_after_the_wrap_counts_a_pre_wrap_resend() {
        let link = SharedLink::default();
        let mut counter = ResendCounter::new(Arc::clone(&link), VIDEO);
        for seq in [65_530, 65_535, 0, 2] {
            counter.handle_write(rtp_packet(seq, 1)).unwrap();
        }
        // The newest is 2; 65 530 (from before the wrap) is a resend, 3 is new
        counter.handle_write(rtp_packet(65_530, 1)).unwrap();
        counter.handle_write(rtp_packet(3, 1)).unwrap();
        let c = snapshot(&link);
        assert_eq!((c.packets_sent, c.packets_resent), (5, 1));
    }

    #[test]
    fn test_unique_nacks_count_a_repeated_request_once_per_window() {
        let mut unique = UniqueNacks::default();
        let t0 = Instant::now();
        let first = nack(&[(10, 0b11)]); // 10, 11, 12
        let first = first.as_any().downcast_ref::<TransportLayerNack>().unwrap();
        assert_eq!(unique.count(first, t0), 3);
        // The browser repeats it one RTT later, adding 13: only 13 is new
        let again = nack(&[(10, 0b111)]);
        let again = again.as_any().downcast_ref::<TransportLayerNack>().unwrap();
        assert_eq!(unique.count(again, t0 + Duration::from_millis(100)), 1);
        // After the window, the same packets count again
        assert_eq!(
            unique.count(again, t0 + UNIQUE_NACK_WINDOW + Duration::from_millis(200)),
            4
        );
    }

    #[test]
    fn test_link_line() {
        let mut c = LinkCounters {
            nacks: 3,
            packets_asked: 7,
            packets_asked_unique: 5,
            packets_sent: 1000,
            bytes_sent: 1_200_000,
            packets_resent: 6,
            bytes_resent: 7_200,
            denied_age: 4,
            denied_keyframe: 3,
            denied_interval: 2,
            denied_budget: 1,
            denied_age_at: None,
            keyframe_requests: 0,
            subscribed_at: None,
            reports: 0,
            keyframes_sent: 0,
            keyframe_bytes_sent: 0,
            last_report: None,
            earlier_reports: [None; EARLIER_REPORTS],
        };
        assert_eq!(
            link_line(&c),
            "video: retransmission: 3 NACKs (7 packets asked, 5 unique), 6 resent (7 KB) of \
             1000 sent | RR none yet | not resent: 4 too old, 3 before the keyframe, 2 too soon, \
             1 over budget"
        );
        c.last_report = Some(ReportSample {
            at: Instant::now(),
            fraction_lost: 0.0125,
            jitter: Duration::from_micros(4_300),
            rtt: Some(Duration::from_millis(103)),
            highest_seq: 0,
            total_lost: 0,
            sender_report: 0,
            denied_age: 0,
        });
        assert!(link_line(&c).contains("| RR loss 1.2%, jitter 4.3 ms, RTT 103 ms | not resent:"));
    }

    #[test]
    fn test_a_report_echoing_the_same_sender_report_carries_no_new_rtt() {
        let link = SharedLink::default();
        // A sender report 100 ms ago (6_554 units of 1/65_536 s), echoed with no delay
        let lsr = ntp_middle(SystemTime::now()).wrapping_sub(6_554);
        let rr = |lsr: u32| -> Box<dyn rtcp::Packet> {
            Box::new(ReceiverReport {
                ssrc: 1,
                reports: vec![ReceptionReport {
                    ssrc: 2,
                    last_sender_report: lsr,
                    ..Default::default()
                }],
                ..Default::default()
            })
        };
        let rtt = |link: &SharedLink| snapshot(link).last_report.and_then(|r| r.rtt);
        record_rtcp(
            &link,
            VIDEO,
            &mut UniqueNacks::default(),
            &[rr(lsr)],
            Instant::now(),
        );
        let first = rtt(&link).expect("an RTT");
        assert!(first >= Duration::from_millis(99) && first < Duration::from_millis(200));
        // The next report, before a new sender report came: the same way out, no new RTT
        record_rtcp(
            &link,
            VIDEO,
            &mut UniqueNacks::default(),
            &[rr(lsr)],
            Instant::now(),
        );
        assert_eq!(rtt(&link), None);
        assert_eq!(snapshot(&link).reports, 2);
        // A new sender report echoed: an RTT again
        record_rtcp(
            &link,
            VIDEO,
            &mut UniqueNacks::default(),
            &[rr(lsr.wrapping_add(1))],
            Instant::now(),
        );
        assert!(rtt(&link).is_some());
    }

    #[test]
    fn test_the_reports_24_bit_signed_loss() {
        assert_eq!(total_lost(5), 5);
        assert_eq!(total_lost(0x00FF_FFFF), -1);
    }

    #[test]
    fn test_sample_between_uses_unique_nacks_and_only_a_new_report() {
        let report = ReportSample {
            at: Instant::now(),
            fraction_lost: 0.02,
            jitter: Duration::from_millis(5),
            rtt: Some(Duration::from_millis(100)),
            highest_seq: 0,
            total_lost: 0,
            sender_report: 0,
            denied_age: 0,
        };
        let before = LinkCounters {
            packets_sent: 1_000,
            bytes_sent: 1_200_000,
            packets_asked: 10,
            packets_asked_unique: 8,
            reports: 4,
            last_report: Some(report),
            ..Default::default()
        };
        let after = LinkCounters {
            packets_sent: 1_250,
            bytes_sent: 1_500_000,
            packets_asked: 20,
            packets_asked_unique: 11,
            ..before
        };
        let s = sample_between(&before, &after, Duration::from_secs(9), report.at);
        assert_eq!(
            (s.packets_sent, s.bytes_sent, s.packets_asked),
            (250, 300_000, 3)
        );
        assert!(!s.new_report, "the same report as before");
        assert_eq!((s.rtt, s.jitter, s.report_loss), (None, None, None));
        let later = LinkCounters {
            reports: 5,
            ..after
        };
        let s = sample_between(&after, &later, Duration::from_secs(10), report.at);
        assert!(s.new_report);
        assert_eq!(s.rtt, Some(Duration::from_millis(100)));
        // What got through between the two reports
        let next = LinkCounters {
            reports: 6,
            last_report: Some(ReportSample {
                at: report.at + Duration::from_secs(1),
                highest_seq: 240,
                total_lost: 4,
                ..report
            }),
            ..later
        };
        let s = sample_between(&later, &next, Duration::from_secs(11), report.at);
        assert_eq!(s.received, Some((236, Duration::from_secs(1))));
    }

    #[test]
    fn test_sample_between_keeps_what_every_report_of_the_interval_said() {
        let clock = Instant::now();
        let ms = Duration::from_millis;
        let report = |at: u64, rtt: Option<u64>, loss: f64, highest_seq: u32, total_lost: i64| {
            ReportSample {
                at: clock + ms(at),
                fraction_lost: loss,
                jitter: ms(at / 100),
                rtt: rtt.map(ms),
                highest_seq,
                total_lost,
                sender_report: 0,
                denied_age: 0,
            }
        };
        let mut before = LinkCounters::default();
        before.add_report(report(4_079, Some(101), 0.0, 1_000, 0));
        // E2 seed 63 in the rate simulator: 293 ms, then the same sender report echoed again
        let mut now = before;
        now.add_report(report(5_561, Some(293), 0.072, 1_400, 28));
        now.add_report(report(6_368, None, 0.0, 1_600, 28));
        let s = sample_between(&before, &now, ms(6_549), clock);
        assert!(s.new_report);
        assert_eq!((s.reports, s.rtt), (2, Some(ms(293))));
        assert_eq!((s.rtt_age, s.rtt_from_earlier), (ms(988), true));
        assert_eq!(s.report_loss, Some(0.072), "the worst, not the last");
        assert_eq!(s.jitter, Some(ms(63)), "a running mean: the last");
        // Cumulative: over both; and each interval's own loss
        assert_eq!(
            (s.received, s.expected),
            (Some((572, ms(2_289))), Some(600))
        );
        assert!((s.interval_losses[0].unwrap() - 0.07).abs() < 1e-9);
        assert_eq!(s.interval_losses[1], Some(0.0));
        // The last one's RTT when it has one; the next sample none of these
        let mut newer = now;
        newer.add_report(report(7_100, Some(350), 0.0, 1_700, 28));
        let s = sample_between(&before, &newer, ms(7_549), clock);
        assert_eq!((s.reports, s.rtt), (3, Some(ms(350))));
        assert_eq!((s.rtt_age, s.rtt_from_earlier), (ms(449), false));
        let s = sample_between(&newer, &newer, ms(8_549), clock);
        assert_eq!((s.reports, s.rtt, s.report_loss), (0, None, None));
        // More than are kept: the latest of them, and the cumulative counts over all
        let mut many = before;
        for i in 1..=14 {
            many.add_report(report(5_000 + i * 50, None, 0.0, 1_000 + 10 * i as u32, 0));
        }
        let s = sample_between(&before, &many, ms(6_000), clock);
        assert_eq!((s.reports, s.expected), (14, Some(140)));
    }

    #[test]
    fn test_the_rtt_of_the_first_of_five_reports_is_not_lost() {
        // A phone's browser, 2026-12-23: a report every 203 ms; only the first to echo a sender
        // report has an RTT, and with 4 kept it was gone by the tick
        let clock = Instant::now();
        let ms = Duration::from_millis;
        let report = |at: u64, rtt: Option<u64>| ReportSample {
            at: clock + ms(at),
            fraction_lost: 0.0,
            jitter: ms(20),
            rtt: rtt.map(ms),
            highest_seq: at as u32,
            total_lost: 0,
            sender_report: 0,
            denied_age: 0,
        };
        let mut before = LinkCounters::default();
        before.add_report(report(1_000, None));
        for count in [5, 6, 10] {
            let mut now = before;
            now.add_report(report(1_020, Some(4)));
            for i in 1..count {
                now.add_report(report(1_020 + i * 90, None));
            }
            let s = sample_between(&before, &now, ms(2_000), clock);
            assert_eq!((s.reports, s.rtt), (count as u32, Some(ms(4))), "{count}");
            assert_eq!((s.rtt_age, s.rtt_from_earlier), (ms(980), true));
        }
    }

    #[test]
    fn test_proactive_totals_are_on_the_callers_clock_from_the_subscription() {
        let clock = Instant::now();
        let at = |ms| clock + Duration::from_millis(ms);
        let mut c = LinkCounters {
            reports: 3,
            denied_age: 9,
            denied_age_at: Some(at(7_930)),
            keyframe_requests: 1,
            last_report: Some(ReportSample {
                at: at(7_610),
                fraction_lost: 0.0,
                jitter: Duration::ZERO,
                rtt: None,
                highest_seq: 70_000,
                total_lost: 82,
                sender_report: 0,
                denied_age: 4,
            }),
            ..LinkCounters::default()
        };
        assert_eq!(proactive_totals(&c, clock), None, "not subscribed");
        c.subscribed_at = Some(at(500));
        let totals = proactive_totals(&c, clock).expect("subscribed");
        assert_eq!(totals.started, Duration::from_millis(500));
        assert_eq!(totals.too_old_at, Duration::from_millis(7_930));
        assert_eq!((totals.too_old, totals.keyframe_requests), (9, 1));
        let report = totals.report.expect("a report");
        assert_eq!(report.at, Duration::from_millis(7_610));
        assert_eq!((report.number, report.too_old), (3, 4));
        assert_eq!((report.highest, report.lost), (70_000, 82));
    }
}
