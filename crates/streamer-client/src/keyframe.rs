//! Keyframe requests from the browser.
//!
//! A PLI (Picture Loss Indication, RFC 4585 6.3.1) is RTCP feedback a receiver sends when it can
//! no longer decode the picture: a lost packet broke the chain of references (each P-frame
//! builds on the previous one, so the error lasts until the next IDR), the decoder hit an error,
//! or it started without a keyframe. A FIR (Full Intra Request, RFC 5104) asks for the same, more
//! forcefully. The browser only sends them when the SDP negotiated `nack pli` / `ccm fir`.
//!
//! webrtc-rs hands inbound RTCP to the application only when an interceptor marks it with
//! `DeliverToApplication`; on the default chain it stops at the interceptors. The forwarder below
//! marks PLI and FIR (and drops the rest, which the other interceptors already used), so they
//! show up as `TrackLocalEvent::OnRtcpPacket` on the session's track. Before dropping it, it
//! records what the NACKs and receiver reports say about the link (see `feedback`). Both look
//! only at what the browser says about the video stream, by its SSRC.

use crate::feedback::{self, SharedLink, UniqueNacks, record_rtcp};
use rtc::{
    interceptor::{Attribute, Interceptor, Packet, StreamInfo, TaggedPacket},
    rtcp::{
        self,
        payload_feedbacks::{
            full_intra_request::FullIntraRequest, picture_loss_indication::PictureLossIndication,
        },
    },
    sansio::Protocol,
    shared::error::Error,
};
use std::{collections::VecDeque, time::Instant};

/// Interceptor slot after every built-in one (the last named slot is 13_000), so the forwarder
/// only narrows the RTCP once all the others have seen it.
pub const FORWARDER_SLOT: usize = 14_000;

/// Whether an RTCP packet asks for a keyframe.
pub fn is_keyframe_request(packet: &dyn rtcp::Packet) -> bool {
    let packet = packet.as_any();
    packet.is::<PictureLossIndication>() || packet.is::<FullIntraRequest>()
}

/// Whether an RTCP packet asks for a keyframe of the stream `ssrc`. A PLI names the stream in its
/// header; a FIR in its entries (RFC 5104 4.3.1.2: the header's media SSRC is not used).
fn asks_for_keyframe_of(packet: &dyn rtcp::Packet, ssrc: u32) -> bool {
    let packet = packet.as_any();
    if let Some(pli) = packet.downcast_ref::<PictureLossIndication>() {
        pli.media_ssrc == ssrc
    } else if let Some(fir) = packet.downcast_ref::<FullIntraRequest>() {
        fir.fir.iter().any(|entry| entry.ssrc == ssrc)
    } else {
        false
    }
}

/// Whether a compound RTCP packet contains a keyframe request.
pub fn contains_keyframe_request(packets: &[Box<dyn rtcp::Packet>]) -> bool {
    packets
        .iter()
        .any(|packet| is_keyframe_request(packet.as_ref()))
}

/// Passes the video stream's inbound PLI and FIR to the application and drops every other
/// inbound RTCP packet. Outbound traffic goes through untouched.
pub struct KeyframeRequestForwarder {
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
    /// Where the NACKs and receiver reports are recorded
    link: SharedLink,
    unique_nacks: UniqueNacks,
    /// The video stream's SSRC: RTCP about any other is not recorded nor passed on
    video_ssrc: u32,
}

impl KeyframeRequestForwarder {
    pub fn new(link: SharedLink, video_ssrc: u32) -> Self {
        Self {
            read_queue: VecDeque::new(),
            write_queue: VecDeque::new(),
            link,
            unique_nacks: UniqueNacks::default(),
            video_ssrc,
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for KeyframeRequestForwarder {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtcp(packets) = &msg.message.packet {
            record_rtcp(
                &self.link,
                self.video_ssrc,
                &mut self.unique_nacks,
                packets,
                msg.now,
            );
            let requests: Vec<Box<dyn rtcp::Packet>> = packets
                .iter()
                .filter(|packet| asks_for_keyframe_of(packet.as_ref(), self.video_ssrc))
                .cloned()
                .collect();
            if requests.is_empty() {
                // Not the application's business; the interceptors before this one used it
                return Ok(());
            }
            // For the proactive IDR: the browser asked by itself
            feedback::update(&self.link, |c| c.keyframe_requests += 1);
            msg.message.packet = Packet::Rtcp(requests);
            msg.message.add(Attribute::DeliverToApplication);
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }
}

impl Interceptor for KeyframeRequestForwarder {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::{
        interceptor::AttributedPacket,
        rtcp::{payload_feedbacks::full_intra_request::FirEntry, receiver_report::ReceiverReport},
        rtp,
    };

    /// The streams' SSRCs in these tests
    const VIDEO: u32 = 2;
    const AUDIO: u32 = 3;

    fn forwarder() -> KeyframeRequestForwarder {
        KeyframeRequestForwarder::new(SharedLink::default(), VIDEO)
    }

    fn pli_for(media_ssrc: u32) -> Box<dyn rtcp::Packet> {
        Box::new(PictureLossIndication {
            sender_ssrc: 1,
            media_ssrc,
        })
    }

    fn pli() -> Box<dyn rtcp::Packet> {
        pli_for(VIDEO)
    }

    /// As browsers send it: the header's media SSRC is 0, the streams are in the entries
    fn fir_for(ssrcs: &[u32]) -> Box<dyn rtcp::Packet> {
        Box::new(FullIntraRequest {
            sender_ssrc: 1,
            media_ssrc: 0,
            fir: ssrcs
                .iter()
                .map(|&ssrc| FirEntry {
                    ssrc,
                    sequence_number: 1,
                })
                .collect(),
        })
    }

    fn fir() -> Box<dyn rtcp::Packet> {
        fir_for(&[VIDEO])
    }

    fn receiver_report() -> Box<dyn rtcp::Packet> {
        Box::new(ReceiverReport::default())
    }

    fn tagged(packet: Packet) -> TaggedPacket {
        TaggedPacket {
            now: Instant::now(),
            transport: Default::default(),
            message: AttributedPacket::from(packet),
        }
    }

    #[test]
    fn test_pli_and_fir_are_keyframe_requests() {
        assert!(contains_keyframe_request(&[pli()]));
        assert!(contains_keyframe_request(&[fir()]));
        // Browsers send compound RTCP: a receiver report first, then the feedback
        assert!(contains_keyframe_request(&[receiver_report(), pli()]));
    }

    #[test]
    fn test_other_rtcp_is_not_a_keyframe_request() {
        assert!(!contains_keyframe_request(&[receiver_report()]));
        assert!(!contains_keyframe_request(&[]));
    }

    #[test]
    fn test_forwarder_keeps_only_keyframe_requests_and_marks_them() {
        let mut forwarder = forwarder();
        forwarder
            .handle_read(tagged(Packet::Rtcp(vec![receiver_report(), pli()])))
            .unwrap();

        let out = forwarder.poll_read().expect("the PLI should go on");
        assert!(out.message.has(&Attribute::DeliverToApplication));
        let Packet::Rtcp(packets) = &out.message.packet else {
            panic!("expected RTCP");
        };
        assert_eq!(packets.len(), 1, "the receiver report is dropped");
        assert!(is_keyframe_request(packets[0].as_ref()));
        assert!(forwarder.poll_read().is_none());
        let counted = feedback::snapshot(&forwarder.link).keyframe_requests;
        assert_eq!(counted, 1);
    }

    #[test]
    fn test_forwarder_passes_only_the_videos_requests() {
        // (what arrives, how many go on)
        for (packets, kept) in [
            (vec![pli_for(AUDIO)], 0),
            (vec![fir_for(&[AUDIO])], 0),
            (vec![fir_for(&[])], 0),
            (vec![pli_for(AUDIO), pli()], 1),
            (vec![pli(), pli_for(AUDIO)], 1),
            (vec![fir_for(&[AUDIO, VIDEO])], 1),
            (vec![fir()], 1),
        ] {
            let mut forwarder = forwarder();
            forwarder
                .handle_read(tagged(Packet::Rtcp(packets)))
                .unwrap();
            let passed = match forwarder.poll_read().map(|out| out.message.packet) {
                Some(Packet::Rtcp(packets)) => {
                    assert!(
                        packets
                            .iter()
                            .all(|p| asks_for_keyframe_of(p.as_ref(), VIDEO))
                    );
                    packets.len()
                }
                Some(_) => panic!("expected RTCP"),
                None => 0,
            };
            assert_eq!(passed, kept);
            let counted = feedback::snapshot(&forwarder.link).keyframe_requests;
            assert_eq!(counted, u64::from(kept > 0));
        }
    }

    #[test]
    fn test_forwarder_drops_rtcp_without_keyframe_requests() {
        let mut forwarder = forwarder();
        forwarder
            .handle_read(tagged(Packet::Rtcp(vec![receiver_report()])))
            .unwrap();
        assert!(forwarder.poll_read().is_none());
    }

    #[test]
    fn test_forwarder_passes_rtp_through_unmarked() {
        let mut forwarder = forwarder();
        forwarder
            .handle_read(tagged(Packet::Rtp(rtp::Packet::default())))
            .unwrap();
        let out = forwarder.poll_read().expect("RTP is not filtered");
        assert!(!out.message.has(&Attribute::DeliverToApplication));
        assert!(matches!(out.message.packet, Packet::Rtp(_)));
    }
}
