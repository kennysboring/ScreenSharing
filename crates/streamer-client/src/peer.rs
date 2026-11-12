//! WebRTC session with one viewer: creates the offer, applies the answer and the ICE candidates.

use crate::handshake::{self, Handshake, Phase, SharedHandshake};
use crate::keyframe::{FORWARDER_SLOT, KeyframeRequestForwarder};
use crate::video::{self, FrameSource};
use common::IceServer;
use rtc::{
    interceptor::{Registry, Slot},
    media_stream::MediaStreamTrack,
    peer_connection::configuration::{
        interceptor_registry::{
            configure_rtcp_reports, configure_simulcast_extension_headers,
            configure_twcc_receiver_only,
        },
        media_engine::MIME_TYPE_H264,
    },
    rtp_transceiver::{
        PayloadType,
        rtp_sender::{
            RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
            RTCRtpEncodingParameters, RtpCodecKind,
        },
    },
};
use std::sync::Arc;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use webrtc::{
    media_stream::track_local::{TrackLocal, static_rtp::TrackLocalStaticRTP},
    peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceConnectionState, RTCIceServer,
        RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSessionDescription, StatsSelector,
        register_default_interceptors,
    },
    rtp_transceiver::RtpSender,
};

#[derive(Clone)]
struct Handler {
    connected_tx: Sender<()>,
    handshake: SharedHandshake,
    closing: video::Closing,
}

/// Connection states after which a failed write is the session ending, not an error.
fn is_ending(state: RTCPeerConnectionState) -> bool {
    matches!(
        state,
        RTCPeerConnectionState::Disconnected
            | RTCPeerConnectionState::Failed
            | RTCPeerConnectionState::Closed
    )
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, _event: RTCPeerConnectionIceEvent) {}
    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        if state == RTCIceConnectionState::Connected {
            handshake::mark(&self.handshake, Phase::IceConnected);
        }
    }
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            handshake::mark(&self.handshake, Phase::Connected);
            let _ = self.connected_tx.try_send(());
        }
        if is_ending(state) {
            self.closing
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        println!("connection state: {state}");
    }
}

pub struct Session {
    pub pc: Arc<dyn PeerConnection>,
    pub track: Arc<TrackLocalStaticRTP>,
    pub sender: Arc<dyn RtpSender>,
    pub answered: bool,
    pub pending: Vec<RTCIceCandidateInit>,
    pub connected_rx: Option<Receiver<()>>,
    /// The shared frame source. The session subscribes to it once the connection is up.
    pub source: FrameSource,
    /// When each handshake phase happened since the viewer joined, logged at subscribe
    pub handshake: SharedHandshake,
    /// Set when the session is going away (see video::Closing)
    pub closing: video::Closing,
}

impl Session {
    /// Applies the viewer's answer, starts sending the shared video and adds the ICE candidates
    /// that arrived before the answer.
    pub async fn apply_answer(&mut self, sdp: &str) {
        let Ok(desc) = RTCSessionDescription::answer(sdp.to_owned()) else {
            return;
        };
        match self.pc.set_remote_description(desc).await {
            Ok(_) => {
                println!("answer applied");
                handshake::mark(&self.handshake, Phase::AnswerApplied);
                self.answered = true;

                if let Ok(payload_type) = negotiated_payload_type(&self.sender).await {
                    if let Some(rx) = self.connected_rx.take() {
                        video::start_session_video(
                            self.track.clone(),
                            payload_type,
                            rx,
                            self.source.clone(),
                            Arc::clone(&self.handshake),
                            Arc::clone(&self.closing),
                        );
                    }
                } else {
                    println!("no codec negotiated");
                }

                spawn_retransmission_report(Arc::clone(&self.pc), Arc::clone(&self.closing));

                for candidate in std::mem::take(&mut self.pending) {
                    let _ = self.pc.add_ice_candidate(candidate).await;
                }
            }
            // Not printed: parse errors can quote the answer's SDP (the viewer's candidates)
            Err(_) => println!("failed to apply the viewer's answer"),
        }
    }

    /// Adds the candidate now if the answer was applied, or keeps it until then.
    pub async fn add_remote_candidate(&mut self, init: RTCIceCandidateInit) {
        if self.answered {
            let _ = self.pc.add_ice_candidate(init).await;
        } else {
            self.pending.push(init)
        }
    }
}

/// H.264 fmtp for Constrained Baseline at `level` (level_idc). profile-level-id is
/// profile_idc 0x42 (Baseline), constraint flags 0xe0 (set0, set1 = Constrained, set2) and the
/// level. Codecs match on the first two bytes only, so the level can differ from the browser's;
/// with level-asymmetry-allowed each side's level is what that side can receive.
fn h264_fmtp_line(level: u8) -> String {
    format!("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e0{level:02x}")
}

/// For tests only (the degraded-network test's comparison without NACK), not a streamer
/// option: set to `1`, sessions offer no generic NACK and nothing answers one; PLI and FIR
/// keyframe requests stay.
pub const TEST_DISABLE_NACK_ENV: &str = "SCREENSHARING_TEST_DISABLE_NACK";

/// Whether [`TEST_DISABLE_NACK_ENV`] is set to `1`.
fn nack_disabled_for_test() -> bool {
    std::env::var_os(TEST_DISABLE_NACK_ENV).is_some_and(|v| v == "1")
}

/// webrtc-rs's default interceptors. With `nack`, as they are: generic NACK offered and answered
/// from a 1024-packet send buffer (configure_nack). Without, the same minus configure_nack.
fn interceptors(
    media_engine: &mut MediaEngine,
    nack: bool,
) -> Result<Registry, rtc::shared::error::Error> {
    if nack {
        return register_default_interceptors(Registry::new(), media_engine);
    }
    configure_simulcast_extension_headers(media_engine)?;
    let registry = configure_twcc_receiver_only(Registry::new(), media_engine)?;
    Ok(configure_rtcp_reports(registry))
}

/// How often each session prints its retransmission counts.
const RETRANSMISSION_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// The retransmission line from the outbound streams' (NACKs received, packets retransmitted),
/// cumulative since the session started.
fn retransmission_line(streams: impl Iterator<Item = (u32, u64)>) -> String {
    let (nacks, packets) =
        streams.fold((0u64, 0u64), |(n, p), (sn, sp)| (n + u64::from(sn), p + sp));
    format!("video: retransmission: {nacks} NACKs received, {packets} packets retransmitted")
}

/// Every [`RETRANSMISSION_REPORT_INTERVAL`] until the session is closing, prints what
/// webrtc-rs's NACK responder did (from the connection's outbound RTP stats).
fn spawn_retransmission_report(pc: Arc<dyn PeerConnection>, closing: video::Closing) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(RETRANSMISSION_REPORT_INTERVAL);
        ticks.tick().await;
        loop {
            ticks.tick().await;
            if closing.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let report = pc
                .get_stats(std::time::Instant::now(), StatsSelector::None)
                .await;
            println!(
                "{}",
                retransmission_line(
                    report
                        .outbound_rtp_streams()
                        .map(|s| (s.nack_count, s.retransmitted_packets_sent))
                )
            );
        }
    });
}

/// The public STUN server, always offered.
const STUN_URL: &str = "stun:stun.l.google.com:19302";

/// STUN plus the TURN servers the signaling server sent (with their temporary credentials).
fn rtc_ice_servers(turn: &[IceServer]) -> Vec<RTCIceServer> {
    let mut servers = vec![RTCIceServer {
        urls: vec![STUN_URL.to_owned()],
        ..Default::default()
    }];
    servers.extend(turn.iter().map(|s| RTCIceServer {
        urls: s.urls.clone(),
        username: s.username.clone().unwrap_or_default(),
        credential: s.credential.clone().unwrap_or_default(),
    }));
    servers
}

/// `turn`: the TURN servers from the signaling server's latest iceServers message (empty
/// without TURN).
pub async fn make_offer(
    source: FrameSource,
    turn: &[IceServer],
) -> Result<(String, Session), Box<dyn std::error::Error>> {
    make_offer_with(source, turn, !nack_disabled_for_test()).await
}

/// [`make_offer`] with generic NACK on or off (see [`interceptors`]).
async fn make_offer_with(
    source: FrameSource,
    turn: &[IceServer],
    nack: bool,
) -> Result<(String, Session), Box<dyn std::error::Error>> {
    let handshake = Handshake::shared(tokio::time::Instant::now());
    let closing: video::Closing = Arc::default();
    let config = RTCConfigurationBuilder::default()
        .with_ice_servers(rtc_ice_servers(turn))
        .build();

    let video_codec = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: h264_fmtp_line(source.h264_level()),
            // Lets the browser ask for a keyframe (PLI, FIR) when it loses the picture
            rtcp_feedback: vec![
                RTCPFeedback {
                    typ: "nack".to_owned(),
                    parameter: "pli".to_owned(),
                },
                RTCPFeedback {
                    typ: "ccm".to_owned(),
                    parameter: "fir".to_owned(),
                },
            ],
        },
        payload_type: 102,
    };

    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(video_codec.clone(), RtpCodecKind::Video)?;
    // Last in the chain: hands PLI/FIR to the session as track events
    let registry = interceptors(&mut media_engine, nack)?.with(
        Slot::from(FORWARDER_SLOT),
        KeyframeRequestForwarder::default(),
    );

    let (connected_tx, connected_rx) = channel::<()>(1);

    let pc = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_handler(Arc::new(Handler {
            connected_tx,
            handshake: Arc::clone(&handshake),
            closing: Arc::clone(&closing),
        }))
        .with_udp_addrs(vec!["0.0.0.0:0"])
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build()
        .await?;

    let ssrc = rand::random::<u32>();
    // RTP track: the session packetizes and timestamps the frames itself (see `rtp`)
    let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "stream".to_string(),
        "track".to_string(),
        "label".to_string(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: video_codec.rtp_codec.clone(),
            ..Default::default()
        }],
    )));

    let pc: Arc<dyn PeerConnection> = Arc::new(pc);
    let sender = pc
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
        .await?;

    let offer = pc.create_offer(None).await?;
    let offer_sdp = offer.sdp.clone();
    pc.set_local_description(offer).await?;

    let session: Session = Session {
        pc,
        track,
        sender,
        answered: false,
        pending: Vec::new(),
        connected_rx: Some(connected_rx),
        source,
        handshake,
        closing,
    };
    Ok((offer_sdp, session))
}

async fn negotiated_payload_type(
    sender: &Arc<dyn RtpSender>,
) -> Result<PayloadType, Box<dyn std::error::Error>> {
    sender
        .get_parameters()
        .await?
        .rtp_parameters
        .codecs
        .first()
        .map(|codec| codec.payload_type)
        .ok_or_else(|| "sender has no codec".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast;
    use webrtc::media_stream::Track;

    #[tokio::test]
    async fn test_offer_without_nack_keeps_pli_and_fir() {
        let (sdp, _session) = make_offer_with(test_source(), &[], false)
            .await
            .expect("should create offer");
        assert!(
            !sdp.lines().any(|l| l == "a=rtcp-fb:102 nack"),
            "no generic NACK"
        );
        assert!(sdp.contains("a=rtcp-fb:102 nack pli"));
        assert!(sdp.contains("a=rtcp-fb:102 ccm fir"));
    }

    #[test]
    fn test_nack_is_on_unless_the_test_variable_says_1() {
        // The variable is not set in the test environment
        assert_eq!(
            std::env::var_os(TEST_DISABLE_NACK_ENV),
            None,
            "unset for this test"
        );
        assert!(!nack_disabled_for_test());
    }

    #[test]
    fn test_retransmission_line_sums_the_streams() {
        assert_eq!(
            retransmission_line([(3, 5), (1, 2)].into_iter()),
            "video: retransmission: 4 NACKs received, 7 packets retransmitted"
        );
        assert_eq!(
            retransmission_line(std::iter::empty()),
            "video: retransmission: 0 NACKs received, 0 packets retransmitted"
        );
    }

    #[test]
    fn test_ending_states() {
        use RTCPeerConnectionState as S;
        for state in [S::Disconnected, S::Failed, S::Closed] {
            assert!(is_ending(state), "{state}");
        }
        for state in [S::New, S::Connecting, S::Connected] {
            assert!(!is_ending(state), "{state}");
        }
    }

    #[test]
    fn test_ice_servers_are_stun_plus_the_turn_ones() {
        assert_eq!(rtc_ice_servers(&[]).len(), 1);
        let servers = rtc_ice_servers(&[IceServer {
            urls: vec!["turn:203.0.113.7:3478?transport=udp".to_owned()],
            username: Some("1700021600:abc".to_owned()),
            credential: Some("cred".to_owned()),
        }]);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls, [STUN_URL]);
        assert_eq!(servers[1].urls, ["turn:203.0.113.7:3478?transport=udp"]);
        assert_eq!(servers[1].username, "1700021600:abc");
        assert_eq!(servers[1].credential, "cred");
    }

    /// A source nobody listens to and that cannot produce keyframes, at the test file's level.
    fn test_source() -> FrameSource {
        source_at_level(crate::video::TEST_VIDEO_H264_LEVEL)
    }

    fn source_at_level(level: u8) -> FrameSource {
        let (frames, _) = broadcast::channel(1);
        FrameSource::new(frames, None, level)
    }

    #[test]
    fn test_h264_fmtp_line_carries_the_level() {
        assert_eq!(
            h264_fmtp_line(0x1f),
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
        );
        assert!(h264_fmtp_line(40).ends_with("profile-level-id=42e028"));
    }

    #[tokio::test]
    async fn test_make_offer_announces_the_source_level() {
        let (sdp, session) = make_offer(source_at_level(40), &[])
            .await
            .expect("should create offer");
        assert!(sdp.contains("profile-level-id=42e028"));
        let _ = session.pc.close().await;
    }

    #[tokio::test]
    async fn test_make_offer_negotiates_h264_video() {
        let (sdp, session) = make_offer(test_source(), &[])
            .await
            .expect("should create offer");

        assert!(sdp.contains("m=video"));
        assert!(sdp.contains("H264/90000"));
        assert!(sdp.contains("profile-level-id=42e01f"));
        assert!(sdp.contains("packetization-mode=1"));
        // The browser may only send the keyframe requests the offer allows
        assert!(sdp.contains("a=rtcp-fb:102 nack pli"));
        assert!(sdp.contains("a=rtcp-fb:102 ccm fir"));
        // Generic NACK, answered by webrtc-rs's responder
        assert!(sdp.lines().any(|l| l == "a=rtcp-fb:102 nack"));
        assert!(!session.answered);
        assert!(session.pending.is_empty());

        let _ = session.pc.close().await;
    }

    #[tokio::test]
    async fn test_make_offer_track_has_ssrc() {
        let (_sdp, session) = make_offer(test_source(), &[])
            .await
            .expect("should create offer");

        let ssrcs = session.track.ssrcs().await;
        assert_eq!(ssrcs.len(), 1);

        let _ = session.pc.close().await;
    }

    #[tokio::test]
    async fn test_negotiated_payload_type_uses_registered_h264() {
        let (_sdp, session) = make_offer(test_source(), &[])
            .await
            .expect("should create offer");

        let payload_type = negotiated_payload_type(&session.sender)
            .await
            .expect("sender should have a codec");
        assert_eq!(payload_type, 102);

        let _ = session.pc.close().await;
    }
}
