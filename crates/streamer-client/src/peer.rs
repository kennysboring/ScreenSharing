//! WebRTC session with one viewer: creates the offer, applies the answer and the ICE candidates.

use crate::feedback::{self, RESEND_COUNTER_SLOT, ResendCounter, SharedLink};
use crate::handshake::{self, Handshake, Phase, SharedHandshake};
use crate::keyframe::{FORWARDER_SLOT, KeyframeRequestForwarder};
use crate::nack_responder::NackResponder;
use crate::video::{self, FrameSource};
use common::{IceServer, SignalMessage, ViewerId};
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
use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc::{Receiver, Sender, UnboundedSender, channel};
use webrtc::{
    media_stream::track_local::{TrackLocal, static_rtp::TrackLocalStaticRTP},
    peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceCandidate, RTCIceCandidateInit, RTCIceConnectionState,
        RTCIceGatheringState, RTCIceServer, RTCPeerConnectionIceEvent, RTCPeerConnectionState,
        RTCSessionDescription,
    },
    rtp_transceiver::RtpSender,
};

/// The streamer's own ICE candidates on their way to the viewers (trickle ICE): for each
/// session, its candidates in the order gathered, then the end of candidates. The serve loop
/// sends them after that viewer's offer.
pub type IceOutbox = UnboundedSender<(ViewerId, SignalMessage)>;

/// Where a local candidate belongs in the offer: its media section and ICE username fragment,
/// so the browser matches it to this session (and drops one from an older session).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct IceTarget {
    mid: Option<String>,
    ufrag: Option<String>,
}

impl IceTarget {
    /// From the offer: the first `a=mid:` and `a=ice-ufrag:` (one bundled media section).
    fn from_sdp(sdp: &str) -> Self {
        let value = |prefix: &str| {
            sdp.lines()
                .find_map(|line| line.trim_end().strip_prefix(prefix))
                .map(str::to_owned)
        };
        Self {
            mid: value("a=mid:"),
            ufrag: value("a=ice-ufrag:"),
        }
    }

    /// An ICE message for `candidate` (the a=candidate value), or the end of candidates when
    /// empty. The library's own `to_json` sets `sdpMid: ""`, which a browser refuses.
    fn message(&self, candidate: String) -> SignalMessage {
        SignalMessage::Ice {
            candidate,
            sdp_mid: self.mid.clone(),
            sdp_mline_index: Some(0),
            username_fragment: self.ufrag.clone(),
        }
    }
}

/// The ICE message for a gathered local candidate; `None` if it cannot be written out.
fn candidate_message(candidate: &RTCIceCandidate, target: &IceTarget) -> Option<SignalMessage> {
    let init = candidate.to_json().ok()?;
    (!init.candidate.is_empty()).then(|| target.message(init.candidate))
}

#[derive(Clone)]
struct Handler {
    connected_tx: Sender<()>,
    handshake: SharedHandshake,
    closing: video::Closing,
    viewer: ViewerId,
    ice_outbox: IceOutbox,
    /// Set from the offer before gathering starts (at set_local_description)
    ice_target: Arc<OnceLock<IceTarget>>,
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
    // Neither the candidate nor an error is ever printed: candidates carry IP addresses
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Some(target) = self.ice_target.get()
            && let Some(message) = candidate_message(&event.candidate, target)
        {
            // Fails only once the serve loop has ended
            let _ = self.ice_outbox.send((self.viewer, message));
        }
    }
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete
            && let Some(target) = self.ice_target.get()
        {
            let _ = self
                .ice_outbox
                .send((self.viewer, target.message(String::new())));
        }
    }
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
    /// What the browser's RTCP and the departing packets say about this viewer's link
    pub link: SharedLink,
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
                            Arc::clone(&self.link),
                        );
                    }
                } else {
                    println!("no codec negotiated");
                }

                spawn_retransmission_report(Arc::clone(&self.link), Arc::clone(&self.closing));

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

/// webrtc-rs's default interceptors (register_default_interceptors) but for NACK. With a
/// `nack` responder: generic NACK offered (`a=rtcp-fb:<pt> nack`, as configure_nack registers
/// it) and answered by ours, in webrtc-rs's responder slot (see `nack_responder`); webrtc-rs's
/// NACK generator is left out, as the streamer receives no media. Without, no generic NACK
/// (PLI and FIR stay).
fn interceptors(
    media_engine: &mut MediaEngine,
    nack: Option<NackResponder>,
) -> Result<Registry, rtc::shared::error::Error> {
    let mut registry = Registry::new();
    if let Some(responder) = nack {
        media_engine.register_feedback(
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            },
            RtpCodecKind::Video,
        );
        registry = registry.with(Slot::NackResponder, responder);
    }
    configure_simulcast_extension_headers(media_engine)?;
    let registry = configure_twcc_receiver_only(registry, media_engine)?;
    Ok(configure_rtcp_reports(registry))
}

/// How often each session prints its retransmission counts.
const RETRANSMISSION_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Every [`RETRANSMISSION_REPORT_INTERVAL`] until the session is closing, prints the link line
/// (NACKs, resends, the latest receiver report; see `feedback`).
fn spawn_retransmission_report(link: SharedLink, closing: video::Closing) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(RETRANSMISSION_REPORT_INTERVAL);
        ticks.tick().await;
        loop {
            ticks.tick().await;
            if closing.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            println!("{}", feedback::link_line(&feedback::snapshot(&link)));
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
/// without TURN). The session's own candidates go to `ice_outbox`, tagged with `viewer`, as
/// they are gathered: send them after the returned offer.
pub async fn make_offer(
    source: FrameSource,
    turn: &[IceServer],
    viewer: ViewerId,
    ice_outbox: IceOutbox,
) -> Result<(String, Session), Box<dyn std::error::Error>> {
    let nack = !nack_disabled_for_test();
    make_offer_with(source, rtc_ice_servers(turn), nack, viewer, ice_outbox).await
}

/// [`make_offer`] with the ICE servers given and generic NACK on or off (see
/// [`interceptors`]).
async fn make_offer_with(
    source: FrameSource,
    ice_servers: Vec<RTCIceServer>,
    nack: bool,
    viewer: ViewerId,
    ice_outbox: IceOutbox,
) -> Result<(String, Session), Box<dyn std::error::Error>> {
    let handshake = Handshake::shared(tokio::time::Instant::now());
    let closing: video::Closing = Arc::default();
    let ice_target: Arc<OnceLock<IceTarget>> = Arc::default();
    let config = RTCConfigurationBuilder::default()
        .with_ice_servers(ice_servers)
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
    // Last in the chain: hands PLI/FIR to the session as track events, recording the NACKs and
    // receiver reports; on the wire side, the counter of new and resent packets
    let link = SharedLink::default();
    let responder = nack.then(|| NackResponder::new(Arc::clone(&link), source.target_rate()));
    let registry = interceptors(&mut media_engine, responder)?
        .with(
            Slot::from(FORWARDER_SLOT),
            KeyframeRequestForwarder::with_link(Arc::clone(&link)),
        )
        .with(
            Slot::from(RESEND_COUNTER_SLOT),
            ResendCounter::new(Arc::clone(&link)),
        );

    let (connected_tx, connected_rx) = channel::<()>(1);

    let pc = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_handler(Arc::new(Handler {
            connected_tx,
            handshake: Arc::clone(&handshake),
            closing: Arc::clone(&closing),
            viewer,
            ice_outbox,
            ice_target: Arc::clone(&ice_target),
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
    // Before set_local_description: that starts gathering, and each candidate needs the target
    let _ = ice_target.set(IceTarget::from_sdp(&offer_sdp));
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
        link,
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
    use std::time::Duration;
    use tokio::sync::broadcast;
    use webrtc::media_stream::Track;

    #[tokio::test]
    async fn test_offer_without_nack_keeps_pli_and_fir() {
        let (outbox, _) = tokio::sync::mpsc::unbounded_channel();
        let (sdp, _session) =
            make_offer_with(test_source(), Vec::new(), false, ViewerId(0), outbox)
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

    #[test]
    fn test_ice_target_comes_from_the_offer() {
        let sdp = "v=0\r\na=group:BUNDLE 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\n\
                   a=ice-ufrag:AbCd\r\na=ice-pwd:x\r\na=mid:0\r\n";
        let target = IceTarget::from_sdp(sdp);
        assert_eq!(target.mid.as_deref(), Some("0"));
        assert_eq!(target.ufrag.as_deref(), Some("AbCd"));
        assert_eq!(IceTarget::from_sdp("v=0\r\n"), IceTarget::default());
    }

    #[test]
    fn test_end_of_candidates_is_an_empty_candidate_for_the_same_section() {
        let target = IceTarget {
            mid: Some("0".to_owned()),
            ufrag: Some("AbCd".to_owned()),
        };
        let json = serde_json::to_value(target.message(String::new())).expect("json");
        assert_eq!(
            json,
            serde_json::json!({"type": "ice", "candidate": "", "sdpMid": "0",
                               "sdpMLineIndex": 0, "usernameFragment": "AbCd"})
        );
    }

    /// The session's own messages: its candidates, each for the offer's section and ufrag,
    /// then the end of candidates, last. Without STUN, so only host candidates (this machine
    /// has a non-loopback interface). Asserts print no candidate.
    #[tokio::test]
    async fn test_local_candidates_then_the_end_go_to_the_outbox() {
        let (outbox, mut inbox) = tokio::sync::mpsc::unbounded_channel();
        let viewer = ViewerId(7);
        let (sdp, _session) = make_offer_with(test_source(), Vec::new(), true, viewer, outbox)
            .await
            .expect("should create offer");
        let target = IceTarget::from_sdp(&sdp);
        assert!(
            target.mid.is_some() && target.ufrag.is_some(),
            "the offer has mid and ufrag"
        );

        let mut candidates = 0;
        loop {
            let (to, message) = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
                .await
                .expect("gathering ends within 5 s")
                .expect("outbox open");
            assert_eq!(to, viewer);
            let SignalMessage::Ice {
                candidate,
                sdp_mid,
                sdp_mline_index,
                username_fragment,
            } = message
            else {
                panic!("only ICE messages go to the outbox");
            };
            assert!(sdp_mid == target.mid, "the offer's mid");
            assert!(username_fragment == target.ufrag, "the offer's ufrag");
            assert_eq!(sdp_mline_index, Some(0));
            if candidate.is_empty() {
                break;
            }
            assert!(candidate.starts_with("candidate:"), "a candidate line");
            candidates += 1;
        }
        assert!(
            candidates >= 1,
            "at least one host candidate before the end"
        );
        let after = tokio::time::timeout(Duration::from_millis(300), inbox.recv()).await;
        assert!(after.is_err(), "nothing after the end of candidates");
    }

    /// An offer without any ICE server: no STUN lookup, so no network (and no DNS wait).
    async fn offline_offer(
        source: FrameSource,
    ) -> Result<(String, Session), Box<dyn std::error::Error>> {
        make_offer_with(source, Vec::new(), true, ViewerId(0), discarded_outbox()).await
    }

    /// An outbox whose receiver is gone: the candidates are not looked at.
    fn discarded_outbox() -> IceOutbox {
        tokio::sync::mpsc::unbounded_channel().0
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
        let (sdp, session) = offline_offer(source_at_level(40))
            .await
            .expect("should create offer");
        assert!(sdp.contains("profile-level-id=42e028"));
        let _ = session.pc.close().await;
    }

    #[tokio::test]
    async fn test_make_offer_negotiates_h264_video() {
        let (sdp, session) = offline_offer(test_source())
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
        let (_sdp, session) = offline_offer(test_source())
            .await
            .expect("should create offer");

        let ssrcs = session.track.ssrcs().await;
        assert_eq!(ssrcs.len(), 1);

        let _ = session.pc.close().await;
    }

    #[tokio::test]
    async fn test_negotiated_payload_type_uses_registered_h264() {
        let (_sdp, session) = offline_offer(test_source())
            .await
            .expect("should create offer");

        let payload_type = negotiated_payload_type(&session.sender)
            .await
            .expect("sender should have a codec");
        assert_eq!(payload_type, 102);

        let _ = session.pc.close().await;
    }
}
