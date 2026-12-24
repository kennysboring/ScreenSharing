//! The session's NACK responder, in the slot of webrtc-rs's own (`Slot::NackResponder`, 4_000),
//! which it replaces: the offer still announces generic NACK (`a=rtcp-fb:<pt> nack`).
//!
//! webrtc-rs's responder resends whatever is asked from a 1024-packet buffer, with no age
//! limit, no budget and no notion of keyframes: on a congested link its resends add to the load
//! that caused the loss (the A and E2 runs of 2026-11-15 resent 2.4 and 6.3 times the packets
//! they sent). This one resends a packet only if:
//! - it was sent within the last second ([`MAX_AGE`]): an older one would arrive too late to
//!   be shown;
//! - it is not before the start of the latest keyframe: the decoder restarts there, so nothing
//!   before it is needed any more;
//! - it was not resent within max(the newest RTT of the receiver reports, [`MIN_RESEND_INTERVAL`])
//!   ([`resend_interval`]): the browser repeats a NACK until the packet arrives, about every RTT, so a repeat sooner
//!   than that asks for a resend still on its way;
//! - the budget allows it: [`BUDGET_SHARE`] of the target (the rate sent over the last second
//!   without one), with [`BUDGET_DEPTH`] of it as the burst.
//!
//! [`BUDGET_SHARE`]: streamer_client::resend_rules::BUDGET_SHARE
//! [`BUDGET_DEPTH`]: streamer_client::resend_rules::BUDGET_DEPTH
//!
//! The resends go straight to the wire side, as webrtc-rs's do (tagged as retransmissions);
//! [`ResendCounter`](crate::feedback::ResendCounter), below this slot, counts them. The denials
//! are counted per reason in the session's link counters.

use crate::feedback::{self, SharedLink, keyframe_packet};
use crate::video::TargetRate;
use rtc::{
    interceptor::{Attribute, AttributedPacket, Interceptor, Packet, StreamInfo, TaggedPacket},
    rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack,
    rtp,
    sansio::Protocol,
    shared::{TransportContext, error::Error},
};
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

// The age limit, the resend interval and the budget live in the library (`resend_rules`), which
// the rate simulator shares
use streamer_client::resend_rules::{Budget, MAX_AGE, resend_interval};
/// Counted with the payload for the budget and the sent rate.
const RTP_HEADER_BYTES: usize = 12;

/// Why a packet asked for again was not resent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// Sent over [`MAX_AGE`] ago, or no longer held
    Age,
    /// Before the start of the latest keyframe
    Keyframe,
    /// Resent within the [`resend_interval`]
    Interval,
    /// Over the resend budget
    Budget,
}

/// A packet sent, held for resending.
struct Held {
    packet: rtp::Packet,
    at: Instant,
    bytes: usize,
    last_resent: Option<Instant>,
}

/// Whether `seq` is before `other`, with wraparound (RFC 3550 A.1).
fn is_before(seq: u16, other: u16) -> bool {
    let ahead = other.wrapping_sub(seq);
    ahead != 0 && ahead < 0x8000
}

/// One outbound stream: the packets of the last [`MAX_AGE`] and where the latest keyframe
/// starts.
#[derive(Default)]
struct Stream {
    held: HashMap<u16, Held>,
    /// Sequence numbers in sending order, to drop the old ones
    order: VecDeque<u16>,
    /// Bytes of the packets held (the rate sent over the last [`MAX_AGE`])
    held_bytes: usize,
    newest: Option<u16>,
    /// The access unit being sent: its RTP timestamp and first sequence number
    unit: Option<(u32, u16)>,
    /// The first packet of the latest keyframe's access unit
    keyframe_start: Option<u16>,
}

impl Stream {
    fn record(&mut self, packet: &rtp::Packet, now: Instant) {
        let seq = packet.header.sequence_number;
        let timestamp = packet.header.timestamp;
        let unit_start = match self.unit {
            Some((ts, first)) if ts == timestamp => first,
            _ => {
                self.unit = Some((timestamp, seq));
                seq
            }
        };
        if keyframe_packet(&packet.payload) {
            self.keyframe_start = Some(unit_start);
        }
        if self.newest.is_none_or(|newest| is_before(newest, seq)) {
            self.newest = Some(seq);
        }
        let bytes = packet.payload.len() + RTP_HEADER_BYTES;
        if let Some(old) = self.held.insert(
            seq,
            Held {
                packet: packet.clone(),
                at: now,
                bytes,
                last_resent: None,
            },
        ) {
            // The same number again (a resend from above this slot): keep one copy counted
            self.held_bytes -= old.bytes;
        } else {
            self.order.push_back(seq);
        }
        self.held_bytes += bytes;
        self.expire(now);
    }

    /// Drops the packets sent over [`MAX_AGE`] before `now`.
    fn expire(&mut self, now: Instant) {
        while let Some(&seq) = self.order.front() {
            match self.held.get(&seq) {
                Some(h) if now.saturating_duration_since(h.at) <= MAX_AGE => break,
                Some(_) => {
                    if let Some(h) = self.held.remove(&seq) {
                        self.held_bytes -= h.bytes;
                    }
                }
                None => {}
            }
            self.order.pop_front();
        }
    }

    /// The rate sent over the last [`MAX_AGE`], bit/s.
    fn sent_bps(&self) -> f64 {
        self.held_bytes as f64 * 8.0 / MAX_AGE.as_secs_f64()
    }
}

/// See the module documentation.
pub struct NackResponder {
    link: SharedLink,
    target: TargetRate,
    streams: HashMap<u32, Stream>,
    budget: Budget,
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl NackResponder {
    pub fn new(link: SharedLink, target: TargetRate) -> Self {
        Self {
            link,
            target,
            streams: HashMap::new(),
            budget: Budget::default(),
            read_queue: VecDeque::new(),
            write_queue: VecDeque::new(),
        }
    }

    /// Decides on each packet `nack` asks for at `now`, the same one not again within `interval`:
    /// the packets to resend, and why the others are not.
    fn answer(
        &mut self,
        nack: &TransportLayerNack,
        now: Instant,
        interval: Duration,
    ) -> (Vec<rtp::Packet>, Vec<Denial>) {
        let mut resend = Vec::new();
        let mut denied = Vec::new();
        let Some(stream) = self.streams.get_mut(&nack.media_ssrc) else {
            return (resend, denied);
        };
        stream.expire(now);
        // The target, not the rate sent: right after a decrease the second before still sent
        // the old rate, and resends at 15% of it overflowed the link the decrease was for
        // (scenario H in the rate simulator, 2026-12-16). Without a target, the rate sent
        let reference = self
            .target
            .get()
            .map_or_else(|| stream.sent_bps(), f64::from);
        for seq in nack.nacks.iter().flat_map(|pair| pair.packet_list()) {
            let Some(held) = stream.held.get_mut(&seq) else {
                // Never sent (a number ahead of the newest) is ignored; sent but gone is age
                if stream.newest.is_some_and(|newest| !is_before(newest, seq)) {
                    denied.push(Denial::Age);
                }
                continue;
            };
            if now.saturating_duration_since(held.at) > MAX_AGE {
                denied.push(Denial::Age);
            } else if stream
                .keyframe_start
                .is_some_and(|start| is_before(seq, start))
            {
                denied.push(Denial::Keyframe);
            } else if held
                .last_resent
                .is_some_and(|at| now.saturating_duration_since(at) < interval)
            {
                denied.push(Denial::Interval);
            } else if !self.budget.take(held.bytes, reference, now) {
                denied.push(Denial::Budget);
            } else {
                held.last_resent = Some(now);
                resend.push(held.packet.clone());
            }
        }
        (resend, denied)
    }

    fn handle_nack(&mut self, nack: &TransportLayerNack, now: Instant) {
        let link = feedback::snapshot(&self.link);
        let reports = link.latest_reports();
        let interval =
            resend_interval(reports.map(|r| (now.saturating_duration_since(r.at), r.rtt)));
        let (resend, denied) = self.answer(nack, now, interval);
        if !denied.is_empty() {
            feedback::update(&self.link, |c| {
                for denial in &denied {
                    match denial {
                        Denial::Age => {
                            c.denied_age += 1;
                            c.denied_age_at = Some(now);
                        }
                        Denial::Keyframe => c.denied_keyframe += 1,
                        Denial::Interval => c.denied_interval += 1,
                        Denial::Budget => c.denied_budget += 1,
                    }
                }
            });
        }
        for packet in resend {
            // Tagged as webrtc-rs's own resends are, for any send history below
            self.write_queue.push_back(TaggedPacket {
                now,
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtp(packet)).with(Attribute::Retransmission),
            });
        }
    }
}

/// Whether the stream negotiated generic NACK (`a=rtcp-fb:<pt> nack`).
fn supports_nack(info: &StreamInfo) -> bool {
    info.rtcp_feedback
        .iter()
        .any(|fb| fb.typ == "nack" && fb.parameter.is_empty())
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for NackResponder {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtcp(packets) = &msg.message.packet {
            for packet in packets {
                if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() {
                    self.handle_nack(nack, msg.now);
                }
            }
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtp(packet) = &msg.message.packet
            && let Some(stream) = self.streams.get_mut(&packet.header.ssrc)
        {
            stream.record(packet, msg.now);
        }
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }
}

impl Interceptor for NackResponder {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        if supports_nack(info) {
            self.streams.insert(info.ssrc, Stream::default());
        }
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.streams.remove(&info.ssrc);
    }

    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feedback::{LinkCounters, ReportSample, snapshot};
    use rtc::rtcp::transport_feedbacks::transport_layer_nack::NackPair;
    use std::sync::Arc;

    const SSRC: u32 = 7;
    /// 1200-byte packets: 1212 with the header
    const PAYLOAD: usize = 1200;

    fn responder(target_bps: Option<u32>) -> (NackResponder, SharedLink) {
        let link = SharedLink::default();
        let target = TargetRate::default();
        if let Some(bps) = target_bps {
            target.set(bps);
        }
        let mut r = NackResponder::new(Arc::clone(&link), target);
        r.streams.insert(SSRC, Stream::default());
        (r, link)
    }

    fn rtp_packet(seq: u16, timestamp: u32, payload: Vec<u8>) -> rtp::Packet {
        let mut packet = rtp::Packet::default();
        packet.header.ssrc = SSRC;
        packet.header.sequence_number = seq;
        packet.header.timestamp = timestamp;
        packet.payload = payload.into();
        packet
    }

    /// A P-slice packet (NAL type 1) of [`PAYLOAD`] bytes.
    fn p_slice(seq: u16, timestamp: u32) -> rtp::Packet {
        let mut payload = vec![0u8; PAYLOAD];
        payload[0] = 0x41;
        rtp_packet(seq, timestamp, payload)
    }

    fn send(r: &mut NackResponder, packet: rtp::Packet, at: Instant) {
        r.handle_write(TaggedPacket {
            now: at,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtp(packet)),
        })
        .unwrap();
        // The packet itself goes on
        assert!(r.poll_write().is_some());
    }

    fn nack_for(seqs: &[u16]) -> TransportLayerNack {
        TransportLayerNack {
            sender_ssrc: 1,
            media_ssrc: SSRC,
            nacks: seqs
                .iter()
                .map(|&packet_id| NackPair {
                    packet_id,
                    lost_packets: 0,
                })
                .collect(),
        }
    }

    /// Feeds `nack` through the read side at `at`; the sequence numbers resent.
    fn ask(r: &mut NackResponder, nack: TransportLayerNack, at: Instant) -> Vec<u16> {
        r.handle_read(TaggedPacket {
            now: at,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(nack)])),
        })
        .unwrap();
        // The NACK goes on to the forwarder above
        assert!(r.poll_read().is_some());
        std::iter::from_fn(|| r.poll_write())
            .map(|tagged| match tagged.message.packet {
                Packet::Rtp(p) => {
                    assert!(
                        tagged
                            .message
                            .attributes
                            .iter()
                            .any(|a| matches!(a, Attribute::Retransmission))
                    );
                    p.header.sequence_number
                }
                _ => panic!("only resends are written"),
            })
            .collect()
    }

    fn denials(link: &SharedLink) -> (u64, u64, u64, u64) {
        let c: LinkCounters = snapshot(link);
        (
            c.denied_age,
            c.denied_keyframe,
            c.denied_interval,
            c.denied_budget,
        )
    }

    /// A receiver report came at `at`, with this RTT or none.
    fn report(link: &SharedLink, at: Instant, rtt: Option<Duration>) {
        feedback::update(link, |c| {
            c.add_report(ReportSample {
                at,
                fraction_lost: 0.0,
                jitter: Duration::ZERO,
                rtt,
                highest_seq: 0,
                total_lost: 0,
                sender_report: 0,
                denied_age: 0,
            });
        });
    }

    #[test]
    fn test_a_report_without_an_rtt_keeps_the_interval_of_the_one_before() {
        let ms = Duration::from_millis;
        let (mut r, link) = responder(Some(4_000_000));
        let t0 = Instant::now();
        report(&link, t0, Some(ms(500)));
        report(&link, t0 + ms(600), None);
        let sent = t0 + ms(700);
        send(&mut r, p_slice(1, 0), sent);
        assert_eq!(ask(&mut r, nack_for(&[1]), sent), [1]);
        for after in [100, 200, 499] {
            assert!(
                ask(&mut r, nack_for(&[1]), sent + ms(after)).is_empty(),
                "{after} ms"
            );
        }
        assert_eq!(ask(&mut r, nack_for(&[1]), sent + ms(500)), [1]);
        assert_eq!(denials(&link), (0, 0, 3, 0));
        // Over 3 s old, the RTT says nothing any more: 100 ms
        report(&link, t0 + ms(2_900), None);
        let sent = t0 + ms(3_001);
        send(&mut r, p_slice(2, 3_000), sent);
        assert_eq!(ask(&mut r, nack_for(&[2]), sent), [2]);
        assert_eq!(ask(&mut r, nack_for(&[2]), sent + ms(100)), [2]);
    }

    #[test]
    fn test_a_nack_repeated_every_100_ms_is_answered_once_per_rtt() {
        // RTT 500 ms; the browser repeats its NACK for packets 10 and 11 every 100 ms for
        // 900 ms (all within a second of sending): one resend each per RTT, 2 each, not 10
        let (mut r, link) = responder(Some(4_000_000));
        let t0 = Instant::now();
        report(&link, t0, Some(Duration::from_millis(500)));
        for seq in 0..20 {
            send(&mut r, p_slice(seq, u32::from(seq / 4) * 3000), t0);
        }
        let mut resent: HashMap<u16, u32> = HashMap::new();
        for i in 0..10 {
            for seq in ask(
                &mut r,
                nack_for(&[10, 11]),
                t0 + Duration::from_millis(100 * i),
            ) {
                *resent.entry(seq).or_default() += 1;
            }
        }
        assert_eq!(resent, HashMap::from([(10, 2), (11, 2)]));
        assert_eq!(denials(&link), (0, 0, 16, 0));
    }

    #[test]
    fn test_without_a_report_the_interval_is_100_ms() {
        let (mut r, link) = responder(Some(4_000_000));
        let t0 = Instant::now();
        send(&mut r, p_slice(1, 0), t0);
        assert_eq!(ask(&mut r, nack_for(&[1]), t0), [1]);
        assert!(ask(&mut r, nack_for(&[1]), t0 + Duration::from_millis(99)).is_empty());
        assert_eq!(
            ask(&mut r, nack_for(&[1]), t0 + Duration::from_millis(100)),
            [1]
        );
        assert_eq!(denials(&link), (0, 0, 1, 0));
    }

    #[test]
    fn test_with_a_target_the_budget_is_the_targets_even_after_a_higher_rate() {
        // Target 1 Mbit/s, but the second before sent 3.98 (a decrease just came): the budget
        // is 15% of the target, 18_750 B/s and 5_625 B deep, four packets at once; 15% of the
        // rate sent would have let 18 through into the link the decrease was for
        let (mut r, link) = responder(Some(1_000_000));
        let t0 = Instant::now();
        for seq in 0..410 {
            send(&mut r, p_slice(seq, 0), t0);
        }
        let asked: Vec<u16> = (100..130).collect();
        assert_eq!(ask(&mut r, nack_for(&asked), t0).len(), 4);
        assert_eq!(denials(&link), (0, 0, 0, 26));
    }

    #[test]
    fn test_the_budget_runs_out_and_refills() {
        // Target 1 Mbit/s, nothing much sent: 15% = 18_750 B/s, 5_625 B deep: four 1212-byte
        // packets at once, then 1212 B every ~65 ms
        let (mut r, link) = responder(Some(1_000_000));
        let t0 = Instant::now();
        for seq in 0..10 {
            send(&mut r, p_slice(seq, 0), t0);
        }
        // 10 packets held (12_120 B): the sent rate is 97 kbit/s, under the target
        let all: Vec<u16> = (0..10).collect();
        assert_eq!(ask(&mut r, nack_for(&all), t0), [0, 1, 2, 3]);
        assert_eq!(denials(&link), (0, 0, 0, 6));
        // 70 ms later: 777 B left + 1312 B refilled covers one more
        assert_eq!(
            ask(&mut r, nack_for(&all[4..]), t0 + Duration::from_millis(70)),
            [4]
        );
        assert_eq!(denials(&link), (0, 0, 0, 11));
    }

    #[test]
    fn test_without_a_target_the_budget_follows_the_rate_sent() {
        // No target (the test file); 20 packets: 1212 * 20 * 8 = 194 kbit/s held, so
        // 15% = 3_636 B/s and 1_091 B deep: under one packet, nothing is resent
        let (mut r, link) = responder(None);
        let t0 = Instant::now();
        for seq in 0..20 {
            send(&mut r, p_slice(seq, 0), t0);
        }
        assert!(ask(&mut r, nack_for(&[5]), t0).is_empty());
        assert_eq!(denials(&link), (0, 0, 0, 1));
        // 410 packets in the last second: 3.98 Mbit/s, so 74_538 B/s and 22_361 B deep. The
        // bucket refills at that rate (it does not jump to the new depth): 300 ms later it is
        // full again, a burst of 18
        for seq in 20..410 {
            send(&mut r, p_slice(seq, 0), t0);
        }
        let asked: Vec<u16> = (100..130).collect();
        let later = t0 + Duration::from_millis(300);
        assert_eq!(ask(&mut r, nack_for(&asked), later).len(), 18);
        assert_eq!(denials(&link), (0, 0, 0, 13));
    }

    #[test]
    fn test_nothing_before_the_latest_keyframe_is_resent() {
        let (mut r, link) = responder(Some(4_000_000));
        let t0 = Instant::now();
        // A P frame (100..=102), then a keyframe access unit: STAP-A with the SPS and PPS
        // (103), the IDR in two FU-A fragments (104, 105), then a P frame (106)
        for seq in 100..=102 {
            send(&mut r, p_slice(seq, 3000), t0);
        }
        let mut stap = vec![0x78, 0x00, 0x04, 0x67, 0x42, 0x00, 0x1f];
        stap.extend([0x00, 0x02, 0x68, 0xce]);
        send(&mut r, rtp_packet(103, 6000, stap), t0);
        send(&mut r, rtp_packet(104, 6000, vec![0x7c, 0x85, 0x88]), t0);
        send(&mut r, rtp_packet(105, 6000, vec![0x7c, 0x45, 0x88]), t0);
        send(&mut r, p_slice(106, 9000), t0);
        assert_eq!(
            ask(&mut r, nack_for(&[101, 102, 103, 104, 106]), t0),
            [103, 104, 106]
        );
        assert_eq!(denials(&link), (0, 2, 0, 0));
    }

    #[test]
    fn test_packets_over_a_second_old_are_not_resent() {
        let (mut r, link) = responder(Some(4_000_000));
        let t0 = Instant::now();
        send(&mut r, p_slice(1, 0), t0);
        send(&mut r, p_slice(2, 0), t0 + Duration::from_millis(600));
        // At 1.2 s: packet 1 is 1.2 s old, packet 2 0.6 s
        assert_eq!(
            ask(&mut r, nack_for(&[1, 2]), t0 + Duration::from_millis(1200)),
            [2]
        );
        // Packet 1 was dropped from the buffer when it aged; 9 was never sent (ignored)
        assert!(!r.streams[&SSRC].held.contains_key(&1));
        assert!(ask(&mut r, nack_for(&[1, 9]), t0 + Duration::from_millis(1300)).is_empty());
        assert_eq!(denials(&link), (2, 0, 0, 0));
        // A new packet's arrival drops the old ones too
        send(&mut r, p_slice(3, 0), t0 + Duration::from_millis(1700));
        assert_eq!(r.streams[&SSRC].order.len(), 1);
        assert_eq!(r.streams[&SSRC].held_bytes, PAYLOAD + RTP_HEADER_BYTES);
    }

    #[test]
    fn test_sequence_numbers_wrap() {
        let (mut r, link) = responder(Some(4_000_000));
        let t0 = Instant::now();
        // A P frame across the wrap, then a keyframe starting at 1 (a single IDR NAL)
        for seq in [65_533, 65_534, 65_535, 0] {
            send(&mut r, p_slice(seq, 3000), t0);
        }
        send(&mut r, rtp_packet(1, 6000, vec![0x65, 0x88]), t0);
        send(&mut r, p_slice(2, 9000), t0);
        // One NACK pair at 65_535 with the bitmask for 0, 1 and 2 (bits 0, 1, 2)
        let nack = TransportLayerNack {
            sender_ssrc: 1,
            media_ssrc: SSRC,
            nacks: vec![NackPair {
                packet_id: 65_535,
                lost_packets: 0b111,
            }],
        };
        // 65_535 and 0 are before the keyframe at 1
        assert_eq!(ask(&mut r, nack, t0), [1, 2]);
        assert_eq!(denials(&link), (0, 2, 0, 0));
        assert_eq!(r.streams[&SSRC].newest, Some(2));
    }

    #[test]
    fn test_a_stream_without_generic_nack_is_not_held() {
        let link = SharedLink::default();
        let mut r = NackResponder::new(link, TargetRate::default());
        let mut info = StreamInfo {
            ssrc: SSRC,
            ..Default::default()
        };
        r.bind_local_stream(&info);
        assert!(r.streams.is_empty());
        info.rtcp_feedback = vec![rtc::interceptor::RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        }];
        r.bind_local_stream(&info);
        assert!(r.streams.contains_key(&SSRC));
    }
}
