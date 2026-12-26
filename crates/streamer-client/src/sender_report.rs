//! The RTCP sender reports of the video and of the audio, in the place of webrtc-rs's.
//!
//! A sender report says which RTP timestamp goes with which moment, and the viewer's browser
//! plays the sound and the picture of the same moment together by it. webrtc-rs's takes a frame's
//! timestamp for the moment its first packet left: the time spent encoding and in the pacer's
//! queue counts as if the picture were that much newer, and not as much for the sound. Here:
//! - the NTP time is the moment the report leaves, as in webrtc-rs's: the viewer's reports echo
//!   it, and the RTT the rate controller follows comes from it (see `feedback`);
//! - the RTP timestamp is that of a frame captured at that same moment, by the clock that times
//!   the captures;
//! - the audio's is counted from its last packet, whose samples and capture time go together: the
//!   sound card's clock drifts from the one that times the captures.

use crate::{audio::SharedAudioClock, feedback, rtp::SharedRtpClock, video::CaptureClock};
use rtc::{
    interceptor::{AttributedPacket, Interceptor, Packet, StreamInfo, TaggedPacket},
    rtcp::sender_report::SenderReport,
    sansio::Protocol,
    shared::{TransportContext, error::Error},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant, SystemTime},
};

/// As webrtc-rs's.
const INTERVAL: Duration = Duration::from_secs(1);

/// The RTP timestamp of what is captured now in a stream; `None` before its first packet.
type RtpNow = Box<dyn Fn() -> Option<u32> + Send + Sync>;

struct Stream {
    ssrc: u32,
    rtp_now: RtpNow,
    next: Option<Instant>,
    packets: u32,
    octets: u32,
}

impl Stream {
    fn new(ssrc: u32, rtp_now: RtpNow) -> Self {
        Self {
            ssrc,
            rtp_now,
            next: None,
            packets: 0,
            octets: 0,
        }
    }

    fn report(&self) -> Option<SenderReport> {
        // One right after the other: the same moment on both clocks
        let (sent, rtp_time) = (SystemTime::now(), (self.rtp_now)()?);
        Some(SenderReport {
            ssrc: self.ssrc,
            ntp_time: feedback::ntp(sent),
            rtp_time,
            packet_count: self.packets,
            octet_count: self.octets,
            ..Default::default()
        })
    }
}

/// Sends a report of each stream every [`INTERVAL`] from its first packet on. Goes in webrtc-rs's
/// slot for it: a slot holds one interceptor, so there is no second report.
pub struct SenderReports {
    /// The video, then the audio if there is any: each with its own times
    streams: Vec<Stream>,
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl SenderReports {
    /// The video's, `ssrc`. `rtp_clock` is set by the session with its first frame.
    pub fn new(ssrc: u32, capture_clock: CaptureClock, rtp_clock: SharedRtpClock) -> Self {
        let rtp_now = move || Some(rtp_clock.get()?.at(capture_clock()));
        Self {
            streams: vec![Stream::new(ssrc, Box::new(rtp_now))],
            read_queue: VecDeque::new(),
            write_queue: VecDeque::new(),
        }
    }

    /// And the audio's, `ssrc`. `audio_clock` is set by the session with each packet.
    pub fn with_audio(
        mut self,
        ssrc: u32,
        capture_clock: CaptureClock,
        audio_clock: SharedAudioClock,
    ) -> Self {
        let rtp_now = move || {
            let last = *audio_clock.lock().ok()?;
            Some(last?.at(capture_clock()))
        };
        self.streams.push(Stream::new(ssrc, Box::new(rtp_now)));
        self
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for SenderReports {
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
            && let Some(stream) = self
                .streams
                .iter_mut()
                .find(|stream| stream.ssrc == packet.header.ssrc)
        {
            stream.packets = stream.packets.wrapping_add(1);
            stream.octets = stream.octets.wrapping_add(packet.payload.len() as u32);
            stream.next.get_or_insert(msg.now + INTERVAL);
        }
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Self::Error> {
        for stream in &mut self.streams {
            if stream.next.is_none_or(|next| now < next) {
                continue;
            }
            stream.next = Some(now + INTERVAL);
            if let Some(report) = stream.report() {
                self.write_queue.push_back(TaggedPacket {
                    now,
                    transport: TransportContext::default(),
                    message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(report)])),
                });
            }
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.streams.iter().filter_map(|stream| stream.next).min()
    }
}

impl Interceptor for SenderReports {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rtp::RtpStamper, video::EncodedFrame};
    use rtc::interceptor::SenderReportBuilder;
    use std::sync::Arc;

    const SSRC: u32 = 7;
    const BASE: u32 = 5000;

    /// A packet of a P-frame captured at `pts`.
    fn packet(stamper: &mut RtpStamper, pts: Duration) -> rtc::rtp::Packet {
        let frame = EncodedFrame {
            data: bytes::Bytes::from_static(&[0x41, 1, 2, 3]),
            pts,
            last_in_frame: true,
            published: Instant::now(),
        };
        stamper.packetize(&frame).expect("packets").remove(0)
    }

    fn write(to: &mut impl Interceptor, packet: rtc::rtp::Packet, now: Instant) {
        to.handle_write(TaggedPacket {
            now,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtp(packet)),
        })
        .expect("written");
        while to.poll_write().is_some() {}
    }

    /// The reports `from` sends when woken up at `now`.
    fn reports(from: &mut impl Interceptor, now: Instant) -> Vec<SenderReport> {
        from.handle_timeout(now).expect("woken up");
        let mut found = Vec::new();
        while let Some(msg) = from.poll_write() {
            if let Packet::Rtcp(packets) = msg.message.packet {
                let reports = packets.iter().map(|p| p.as_any().downcast_ref());
                found.extend(reports.flatten().cloned());
            }
        }
        found
    }

    /// Ours and webrtc-rs's, a second after the same packet, captured `queued` before it left.
    fn both(queued: Duration) -> (SenderReport, SenderReport) {
        // The capture clock: any origin
        let start = Instant::now();
        let clock: CaptureClock = Arc::new(move || Duration::from_secs(900) + start.elapsed());
        let rtp_clock = SharedRtpClock::default();
        let mut stamper = RtpStamper::new(SSRC, 102, 0, BASE).with_clock(Arc::clone(&rtp_clock));
        let packet = packet(&mut stamper, clock() - queued);
        let mut ours = SenderReports::new(SSRC, clock, rtp_clock);
        let mut library = SenderReportBuilder::new().build();
        library.bind_local_stream(&StreamInfo {
            ssrc: SSRC,
            clock_rate: 90_000,
            ..Default::default()
        });
        let written = Instant::now();
        write(&mut ours, packet.clone(), written);
        write(&mut library, packet, written);
        // Really waited: both read the wall clock
        std::thread::sleep(INTERVAL);
        let sent = Instant::now();
        let ours = reports(&mut ours, sent);
        let library = reports(&mut library, sent);
        assert_eq!((ours.len(), library.len()), (1, 1));
        (ours[0].clone(), library[0].clone())
    }

    /// `a` - `b` in ms, for RTP timestamps.
    fn rtp_ms(a: u32, b: u32) -> f64 {
        f64::from(a.wrapping_sub(b) as i32) / 90.0
    }

    #[test]
    fn test_the_rtp_time_is_that_of_a_capture_at_the_moment_of_the_report() {
        for queued in [0, 700] {
            let (ours, library) = both(Duration::from_millis(queued));
            // The frame has BASE, was captured `queued` before it left, and that was 1 s ago
            let off = rtp_ms(ours.rtp_time, BASE) - queued as f64 - 1000.0;
            assert!((-1.0..100.0).contains(&off), "{queued} ms: {off} ms off");
            // What this is for: webrtc-rs's leaves the queue out
            let left_out = rtp_ms(ours.rtp_time, library.rtp_time) - queued as f64;
            assert!(left_out.abs() < 20.0, "{queued} ms: {left_out} ms off");
        }
    }

    #[test]
    fn test_the_ntp_time_is_the_moment_of_the_report_however_old_the_frame() {
        for queued in [0, 700] {
            let before = feedback::ntp(SystemTime::now());
            let (ours, _) = both(Duration::from_millis(queued));
            let after = feedback::ntp(SystemTime::now());
            assert!((before..=after).contains(&ours.ntp_time), "{queued} ms");
        }
    }

    #[test]
    fn test_the_rtt_is_the_one_webrtc_rss_report_gives() {
        for queued in [0, 700] {
            let (ours, library) = both(Duration::from_millis(queued));
            // The viewer echoes each 50 ms after it, 30 of them its own: 20 ms of RTT
            let units = |ms: u32| ms * 65_536 / 1000;
            let back = feedback::ntp_middle(SystemTime::now()).wrapping_add(units(50));
            let rtt = |report: &SenderReport| {
                let lsr = (report.ntp_time >> 16) as u32;
                feedback::rtt(back, lsr, units(30)).expect("an RTT")
            };
            let (ours, library) = (rtt(&ours), rtt(&library));
            let apart = ours.abs_diff(library);
            assert!(apart < Duration::from_millis(5), "{ours:?}, {library:?}");
            let range = Duration::from_millis(19)..Duration::from_millis(100);
            assert!(range.contains(&ours), "{queued} ms in the queue: {ours:?}");
        }
    }

    #[test]
    fn test_a_report_a_second_from_the_first_packet_on_and_the_videos_alone_counted() {
        let rtp_clock = SharedRtpClock::default();
        let start = Instant::now();
        let clock: CaptureClock = Arc::new(move || start.elapsed());
        let mut stamper = RtpStamper::new(SSRC, 102, 0, BASE).with_clock(Arc::clone(&rtp_clock));
        let mut ours = SenderReports::new(SSRC, clock, rtp_clock);
        assert_eq!(ours.poll_timeout(), None, "nothing sent yet");
        assert!(reports(&mut ours, start + 5 * INTERVAL).is_empty());

        let video = packet(&mut stamper, Duration::ZERO);
        let mut other = video.clone();
        other.header.ssrc = SSRC + 1;
        write(&mut ours, other, start);
        assert_eq!(ours.poll_timeout(), None, "not the video");
        write(&mut ours, video.clone(), start);
        write(&mut ours, video, start);
        assert_eq!(ours.poll_timeout(), Some(start + INTERVAL));

        let mut sent = Vec::new();
        for tick in 1..=50 {
            sent.extend(reports(
                &mut ours,
                start + tick * Duration::from_millis(100),
            ));
        }
        assert_eq!(sent.len(), 5, "in 5 s");
        assert_eq!(sent[0].ssrc, SSRC);
        assert_eq!((sent[0].packet_count, sent[0].octet_count), (2, 8));
    }
}
