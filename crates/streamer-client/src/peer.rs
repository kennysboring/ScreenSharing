//! WebRTC session with one viewer: creates the offer, applies the answer and the ICE candidates.

use crate::feedback::{self, RESEND_COUNTER_SLOT, ResendCounter, SharedLink};
use crate::handshake::{self, Handshake, Phase, SharedHandshake};
use crate::keyframe::{FORWARDER_SLOT, KeyframeRequestForwarder};
use crate::nack_responder::NackResponder;
use crate::rtp::{RtpStamper, SharedRtpClock};
use crate::sender_report::SenderReports;
use crate::video::{self, FrameSource};
use common::{IceServer, SignalMessage, ViewerId};
use rtc::{
    interceptor::{ReceiverReportBuilder, Registry, Slot},
    media_stream::MediaStreamTrack,
    peer_connection::configuration::{
        interceptor_registry::{
            configure_simulcast_extension_headers, configure_twcc_receiver_only,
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

/// Sessions whose connection failed (ICE gave up): the serve loop closes them and drops them
/// from its map, without waiting for the server's ViewerLeft (which may never come for a
/// viewer whose network vanished).
pub type FailedOutbox = UnboundedSender<ViewerId>;

/// Where a session's events go.
#[derive(Clone)]
pub struct SessionEvents {
    pub ice: IceOutbox,
    pub failed: FailedOutbox,
}

/// ICE's disconnected and failed timeouts and keepalive interval (webrtc-rs defaults: 5 s,
/// 25 s after that, 2 s), shortened by tests.
#[derive(Debug, Clone, Copy)]
pub struct IceTimeouts {
    pub disconnected: std::time::Duration,
    pub failed: std::time::Duration,
    pub keepalive: std::time::Duration,
}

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
    failed: FailedOutbox,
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
            // Back from Disconnected: the session is in use again (in the rate controller and
            // the backpressure, and a failed write is an error again). Once the serve loop
            // closed the connection it can never come back here.
            self.closing
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        if is_ending(state) {
            self.closing
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if state == RTCPeerConnectionState::Failed {
            // Fails only once the serve loop has ended
            let _ = self.failed.send(self.viewer);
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
    ssrc: u32,
    /// The RTP timestamps' clock, for the sender reports
    rtp_clock: SharedRtpClock,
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
                        // Random sequence start and timestamp base, as RFC 3550 asks
                        let stamper = RtpStamper::new(
                            self.ssrc,
                            payload_type,
                            rand::random(),
                            rand::random(),
                        )
                        .with_clock(Arc::clone(&self.rtp_clock));
                        video::start_session_video(
                            self.track.clone(),
                            stamper,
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
/// (PLI and FIR stay). The sender reports are ours too, in the slot of webrtc-rs's (see
/// `sender_report`).
fn interceptors(
    media_engine: &mut MediaEngine,
    nack: Option<NackResponder>,
    sender_reports: SenderReports,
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
    // configure_rtcp_reports would add webrtc-rs's sender reports
    Ok(registry
        .with(Slot::ReceiverReport, ReceiverReportBuilder::new().build())
        .with(Slot::SenderReport, sender_reports))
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

/// webrtc-rs's settings, with ICE's timeouts if given.
fn setting_engine(ice_timeouts: Option<IceTimeouts>) -> webrtc::peer_connection::SettingEngine {
    let builder = webrtc::peer_connection::SettingEngineBuilder::new();
    match ice_timeouts {
        Some(t) => builder
            .with_ice_timeouts(Some(t.disconnected), Some(t.failed), Some(t.keepalive))
            .build(),
        None => builder.build(),
    }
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
/// without TURN). The session's own candidates go to `events.ice`, tagged with `viewer`, as
/// they are gathered: send them after the returned offer; `events.failed` gets `viewer` if its
/// connection fails.
pub async fn make_offer(
    source: FrameSource,
    turn: &[IceServer],
    viewer: ViewerId,
    events: SessionEvents,
) -> Result<(String, Session), Box<dyn std::error::Error>> {
    let nack = !nack_disabled_for_test();
    make_offer_with(source, rtc_ice_servers(turn), nack, viewer, events, None).await
}

/// [`make_offer`] with the ICE servers given, generic NACK on or off (see [`interceptors`]),
/// and ICE's timeouts if not webrtc-rs's defaults.
async fn make_offer_with(
    source: FrameSource,
    ice_servers: Vec<RTCIceServer>,
    nack: bool,
    viewer: ViewerId,
    events: SessionEvents,
    ice_timeouts: Option<IceTimeouts>,
) -> Result<(String, Session), Box<dyn std::error::Error>> {
    let SessionEvents {
        ice: ice_outbox,
        failed,
    } = events;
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

    // The video stream's: neither the RTCP about any other nor its packets are the rate
    // controller's business
    let ssrc = rand::random::<u32>();
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(video_codec.clone(), RtpCodecKind::Video)?;
    // Last in the chain: hands PLI/FIR to the session as track events, recording the NACKs and
    // receiver reports; on the wire side, the counter of new and resent packets
    let link = SharedLink::default();
    let responder = nack.then(|| NackResponder::new(Arc::clone(&link), source.target_rate()));
    let rtp_clock = SharedRtpClock::default();
    let sender_reports = SenderReports::new(ssrc, source.clock(), Arc::clone(&rtp_clock));
    let registry = interceptors(&mut media_engine, responder, sender_reports)?
        .with(
            Slot::from(FORWARDER_SLOT),
            KeyframeRequestForwarder::new(Arc::clone(&link), ssrc),
        )
        .with(
            Slot::from(RESEND_COUNTER_SLOT),
            ResendCounter::new(Arc::clone(&link), ssrc),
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
            failed,
            ice_target: Arc::clone(&ice_target),
        }))
        .with_udp_addrs(vec!["0.0.0.0:0"])
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine(ice_timeouts))
        .build()
        .await?;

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
        ssrc,
        rtp_clock,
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
    use rtc::{
        interceptor::{Interceptor, Packet, StreamInfo, TaggedPacket},
        peer_connection::configuration::interceptor_registry::configure_rtcp_reports,
        rtcp::{
            payload_feedbacks::picture_loss_indication::PictureLossIndication,
            sender_report::SenderReport,
        },
        sansio::Protocol,
        shared::error::Error,
    };
    use std::{collections::VecDeque, sync::Mutex, time::Duration};
    use tokio::sync::broadcast;
    use webrtc::media_stream::Track;

    #[tokio::test]
    async fn test_offer_without_nack_keeps_pli_and_fir() {
        let (outbox, _) = tokio::sync::mpsc::unbounded_channel();
        let (sdp, _session) = make_offer_with(
            test_source(),
            Vec::new(),
            false,
            ViewerId(0),
            events(outbox),
            None,
        )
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
        let (sdp, _session) = make_offer_with(
            test_source(),
            Vec::new(),
            true,
            viewer,
            events(outbox),
            None,
        )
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
        make_offer_with(
            source,
            Vec::new(),
            true,
            ViewerId(0),
            events(discarded_outbox()),
            None,
        )
        .await
    }

    /// An outbox whose receiver is gone: the candidates are not looked at.
    fn discarded_outbox() -> IceOutbox {
        tokio::sync::mpsc::unbounded_channel().0
    }

    /// `ice` for the candidates; failures go nowhere.
    fn events(ice: IceOutbox) -> SessionEvents {
        SessionEvents {
            ice,
            failed: tokio::sync::mpsc::unbounded_channel().0,
        }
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
    // ---- A real connection over loopback, through a UDP relay that can cut the link ----

    /// Relays UDP between the streamer's session (side A) and a local answerer (side B); with
    /// `cut` set, drops everything, as a network that vanished.
    struct Relay {
        a: std::net::SocketAddr,
        b: std::net::SocketAddr,
        cut: Arc<std::sync::atomic::AtomicBool>,
    }

    async fn relay_to(answerer: std::net::SocketAddr) -> Relay {
        use std::sync::atomic::Ordering;
        let a = Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind"),
        );
        let b = Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind"),
        );
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let relay = Relay {
            a: a.local_addr().expect("addr"),
            b: b.local_addr().expect("addr"),
            cut: Arc::clone(&cut),
        };
        tokio::spawn(async move {
            let (mut from_a, mut from_b) = ([0u8; 2048], [0u8; 2048]);
            let mut streamer = None;
            loop {
                tokio::select! {
                    Ok((n, from)) = a.recv_from(&mut from_a) => {
                        streamer = Some(from);
                        if !cut.load(Ordering::Relaxed) {
                            let _ = b.send_to(&from_a[..n], answerer).await;
                        }
                    }
                    Ok((n, _)) = b.recv_from(&mut from_b) => {
                        if let Some(to) = streamer && !cut.load(Ordering::Relaxed) {
                            let _ = a.send_to(&from_b[..n], to).await;
                        }
                    }
                }
            }
        });
        relay
    }

    /// The viewer's side: counts the RTP packets it gets, and asks for a keyframe of the first
    /// one's stream, then of a stream there is not.
    struct Viewer {
        gathered: tokio::sync::mpsc::Sender<()>,
        packets: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for Viewer {
        async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
            if state == RTCIceGatheringState::Complete {
                let _ = self.gathered.try_send(());
            }
        }

        async fn on_track(&self, track: Arc<dyn webrtc::media_stream::track_remote::TrackRemote>) {
            use webrtc::media_stream::track_remote::TrackRemoteEvent;
            let packets = Arc::clone(&self.packets);
            tokio::spawn(async move {
                let pli = |media_ssrc: u32| -> Vec<Box<dyn rtc::rtcp::Packet>> {
                    vec![Box::new(PictureLossIndication {
                        sender_ssrc: 1,
                        media_ssrc,
                    })]
                };
                while let Some(event) = track.poll().await {
                    match event {
                        TrackRemoteEvent::OnRtpPacket(packet) => {
                            let ssrc = packet.header.ssrc;
                            if packets.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                                let _ = track.write_rtcp(pli(ssrc)).await;
                                let _ = track.write_rtcp(pli(ssrc.wrapping_add(1))).await;
                            }
                        }
                        TrackRemoteEvent::OnEnded => break,
                        _ => {}
                    }
                }
            });
        }
    }

    /// What reached the viewer: the sender reports, with when each came, and the last RTP
    /// timestamp.
    #[derive(Default)]
    struct Received {
        reports: Vec<(std::time::Instant, SenderReport)>,
        last_rtp: u32,
    }

    /// Records it on the viewer's side, and changes nothing.
    #[derive(Default)]
    struct Recorder {
        received: Arc<Mutex<Received>>,
        read_queue: VecDeque<TaggedPacket>,
        write_queue: VecDeque<TaggedPacket>,
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for Recorder {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Error = Error;
        type Time = std::time::Instant;

        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            let mut received = self.received.lock().expect("not poisoned");
            match &msg.message.packet {
                Packet::Rtp(packet) => received.last_rtp = packet.header.timestamp,
                Packet::Rtcp(packets) => {
                    let reports = packets.iter().map(|p| p.as_any().downcast_ref());
                    let reports = reports.flatten().cloned();
                    received.reports.extend(reports.map(|r| (msg.now, r)));
                }
                _ => {}
            }
            drop(received);
            self.read_queue.push_back(msg);
            Ok(())
        }
        fn poll_read(&mut self) -> Option<TaggedPacket> {
            self.read_queue.pop_front()
        }
        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.write_queue.push_back(msg);
            Ok(())
        }
        fn poll_write(&mut self) -> Option<TaggedPacket> {
            self.write_queue.pop_front()
        }
    }

    impl Interceptor for Recorder {
        fn bind_local_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
    }

    /// How long before they are published the frames of [`connected_session`] were captured: as
    /// if encoding and the queue took this long.
    const CAPTURE_AGE: Duration = Duration::from_secs(2);

    /// A session connected to a local viewer through a [`Relay`], ICE timeouts shortened
    /// (disconnected after 1 s without traffic, failed 2 s later), fed an SPS/PPS/IDR and P
    /// frames every 33 ms, each captured [`CAPTURE_AGE`] before. Returns the session, the relay, the viewer's packet count, the
    /// frames' sender (its receiver count shows whether the session's video task still
    /// runs), the failed sessions' inbox, the viewer's peer connection, and what it received.
    async fn connected_session() -> (
        Session,
        Relay,
        Arc<std::sync::atomic::AtomicU32>,
        broadcast::Sender<crate::video::EncodedFrame>,
        tokio::sync::mpsc::UnboundedReceiver<ViewerId>,
        Arc<dyn PeerConnection>,
        Arc<Mutex<Received>>,
    ) {
        let (frames, _) = broadcast::channel(64);
        let start = std::time::Instant::now();
        let source = FrameSource::new(frames.clone(), None, crate::video::TEST_VIDEO_H264_LEVEL)
            .with_clock(Arc::new(move || CAPTURE_AGE + start.elapsed()));
        let (failed_tx, failed_rx) = tokio::sync::mpsc::unbounded_channel();
        let events = SessionEvents {
            ice: discarded_outbox(),
            failed: failed_tx,
        };
        let timeouts = IceTimeouts {
            disconnected: std::time::Duration::from_secs(1),
            failed: std::time::Duration::from_secs(2),
            keepalive: std::time::Duration::from_millis(200),
        };
        let (offer, mut session) = make_offer_with(
            source,
            Vec::new(),
            true,
            ViewerId(3),
            events,
            Some(timeouts),
        )
        .await
        .expect("offer");

        // The viewer: a webrtc-rs peer on loopback
        let mut media = MediaEngine::default();
        media.register_default_codecs().expect("codecs");
        let (gathered_tx, mut gathered_rx) = channel(1);
        let packets = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let recorder = Recorder::default();
        let received = Arc::clone(&recorder.received);
        let viewer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media)
                .with_handler(Arc::new(Viewer {
                    gathered: gathered_tx,
                    packets: Arc::clone(&packets),
                }))
                .with_udp_addrs(vec!["127.0.0.1:0"])
                .with_interceptor_registry(
                    configure_rtcp_reports(Registry::new())
                        .with(Slot::from(RESEND_COUNTER_SLOT), recorder),
                )
                .build()
                .await
                .expect("viewer peer"),
        );
        viewer
            .set_remote_description(RTCSessionDescription::offer(offer.clone()).expect("offer"))
            .await
            .expect("remote offer");
        let answer = viewer.create_answer(None).await.expect("answer");
        viewer
            .set_local_description(answer)
            .await
            .expect("local answer");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), gathered_rx.recv()).await;
        let answer = viewer.local_description().await.expect("answer").sdp;

        // Each side sees only the relay: the answer's candidates point to its side A, the
        // viewer gets one candidate at its side B
        let real = answer
            .lines()
            .find_map(|l| {
                let f: Vec<&str> = l.strip_prefix("a=candidate:")?.split(' ').collect();
                format!("{}:{}", f.get(4)?, f.get(5)?)
                    .parse::<std::net::SocketAddr>()
                    .ok()
            })
            .expect("a viewer candidate");
        let relay = relay_to(real).await;
        let mut rewritten = String::new();
        let mut placed = false;
        for line in answer.lines() {
            if line.starts_with("a=candidate:") {
                if !placed {
                    rewritten += &format!(
                        "a=candidate:1 1 udp 2130706431 127.0.0.1 {} typ host\r\n",
                        relay.a.port()
                    );
                    placed = true;
                }
                continue;
            }
            rewritten += line;
            rewritten += "\r\n";
        }
        let target = IceTarget::from_sdp(&offer);
        viewer
            .add_ice_candidate(RTCIceCandidateInit {
                candidate: format!(
                    "candidate:1 1 udp 2130706431 127.0.0.1 {} typ host",
                    relay.b.port()
                ),
                sdp_mid: target.mid.clone(),
                sdp_mline_index: Some(0),
                username_fragment: target.ufrag.clone(),
                ..Default::default()
            })
            .await
            .expect("viewer candidate");
        session.apply_answer(&rewritten).await;

        // Frames: a keyframe, then P frames every 33 ms
        let feed = frames.clone();
        tokio::spawn(async move {
            let frame = |nal: u8, pts: Duration| crate::video::EncodedFrame {
                data: bytes::Bytes::from(vec![nal, 0x88, 0x84, 0x21]),
                pts,
                last_in_frame: nal == 5 || nal == 1,
                published: std::time::Instant::now(),
            };
            let mut ms = 0;
            let pts = start.elapsed();
            for nal in [0x67, 0x68, 0x65] {
                let _ = feed.send(frame(nal, pts));
            }
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(33)).await;
                ms += 33;
                let pts = start.elapsed();
                // Every second a new keyframe, for a session that waits for one
                if ms % 990 == 0 {
                    for nal in [0x67, 0x68, 0x65] {
                        let _ = feed.send(frame(nal, pts));
                    }
                } else {
                    // Fails while nobody is subscribed (yet, or any more): the clock goes on
                    let _ = feed.send(frame(0x41, pts));
                }
            }
        });
        let waiting = std::time::Instant::now();
        while packets.load(std::sync::atomic::Ordering::Relaxed) < 10 {
            assert!(
                waiting.elapsed() < std::time::Duration::from_secs(10),
                "no video reached the viewer"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        (session, relay, packets, frames, failed_rx, viewer, received)
    }

    async fn wait_until(what: &str, limit: std::time::Duration, mut done: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed() < limit, "{what}: not within {limit:?}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_the_viewers_rtcp_about_the_video_is_recorded() {
        // The SSRC the RTCP is filtered by is the one on the wire: over a real connection the
        // viewer's reports come through, with an RTT, and so does the PLI for the stream it
        // gets, but not the one for another stream
        let (session, _relay, _packets, _frames, _failed, _viewer, _) = connected_session().await;
        let link = Arc::clone(&session.link);
        let mut rtt = None;
        wait_until(
            "a report with an RTT",
            std::time::Duration::from_secs(10),
            || {
                let last = feedback::snapshot(&link).last_report;
                rtt = rtt.or(last.and_then(|r| r.rtt));
                rtt.is_some()
            },
        )
        .await;
        // Far below CAPTURE_AGE: the time since the capture is not in it
        assert!(rtt < Some(std::time::Duration::from_millis(500)), "{rtt:?}");
        assert_eq!(feedback::snapshot(&link).keyframe_requests, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_the_viewer_gets_one_sender_report_a_second_on_the_capture_clock() {
        let (_session, _relay, _packets, _frames, _failed, _viewer, received) =
            connected_session().await;
        wait_until("five sender reports", Duration::from_secs(10), || {
            received.lock().expect("not poisoned").reports.len() >= 5
        })
        .await;
        let received = received.lock().expect("not poisoned");
        // A second sender of them would put its own in between
        for pair in received.reports.windows(2) {
            let apart = pair[1].0.duration_since(pair[0].0);
            assert!(apart > Duration::from_millis(700), "{apart:?} apart");
            // The two clocks advance together
            let (ntp, rtp) = (
                (pair[1].1.ntp_time - pair[0].1.ntp_time) as f64 / 2f64.powi(32),
                f64::from(pair[1].1.rtp_time.wrapping_sub(pair[0].1.rtp_time)) / 90_000.0,
            );
            assert!((ntp - rtp).abs() < 0.02, "{ntp} s and {rtp} s");
        }
        // At the last one, the newest picture there was had been captured CAPTURE_AGE before
        let (at, report) = received.reports.last().expect("five");
        let since = at.elapsed().as_secs_f64();
        let ahead = f64::from(report.rtp_time.wrapping_sub(received.last_rtp) as i32) / 90_000.0;
        let age = ahead + since;
        assert!((1.8..2.5).contains(&age), "{age} s");
    }

    #[test]
    fn test_the_sender_reports_are_ours_alone() {
        let reports = SenderReports::new(
            1,
            crate::video::clock_since(std::time::Instant::now()),
            SharedRtpClock::default(),
        );
        let registry = interceptors(&mut MediaEngine::default(), None, reports).expect("registry");
        let senders: Vec<String> = registry
            .slots()
            .into_iter()
            .map(|(_, name)| name)
            .filter(|name| name.contains("SenderReport"))
            .collect();
        assert_eq!(senders, ["SenderReports"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_a_session_back_from_disconnected_is_in_use_again() {
        use std::sync::atomic::Ordering;
        let (session, relay, packets, frames, _failed, _viewer, _) = connected_session().await;
        // 1.5 s without traffic: Disconnected (after 1 s), not yet Failed (3 s)
        relay.cut.store(true, Ordering::Relaxed);
        wait_until(
            "closing on Disconnected",
            std::time::Duration::from_secs(3),
            || session.closing.load(Ordering::Relaxed),
        )
        .await;
        relay.cut.store(false, Ordering::Relaxed);
        // Back to Connected: closing off, the session's video task still running and reaching
        // the viewer
        wait_until("back in use", std::time::Duration::from_secs(5), || {
            !session.closing.load(Ordering::Relaxed)
        })
        .await;
        let before = packets.load(Ordering::Relaxed);
        wait_until(
            "video after the reconnection",
            std::time::Duration::from_secs(5),
            || packets.load(Ordering::Relaxed) > before + 10,
        )
        .await;
        assert_eq!(
            frames.receiver_count(),
            1,
            "the video task is still subscribed"
        );
        // In the rate controller and the backpressure again, and a failed write is an error
        let now = std::time::Instant::now();
        assert!(crate::pressure::counted_until(false, Some(now), now).is_some());
        assert!(!session.closing.load(Ordering::Relaxed));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_after_failed_the_session_reports_itself_and_its_video_task_ends_on_close() {
        use std::sync::atomic::Ordering;
        let (session, relay, packets, frames, mut failed, _viewer, _) = connected_session().await;
        relay.cut.store(true, Ordering::Relaxed);
        // Failed 1 + 2 s after the last traffic: the session says so on its own
        let reported = tokio::time::timeout(std::time::Duration::from_secs(6), failed.recv())
            .await
            .expect("Failed reported");
        assert_eq!(reported, Some(ViewerId(3)));
        assert!(session.closing.load(Ordering::Relaxed));
        // What the RTP writes do once ICE has failed, before anyone closes the connection
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let probe = rtc::rtp::Packet {
            header: rtc::rtp::Header {
                version: 2,
                payload_type: 102,
                sequence_number: 1,
                ssrc: session.track.ssrcs().await.first().copied().unwrap_or(0),
                ..Default::default()
            },
            payload: bytes::Bytes::from_static(&[0x41, 0x88]),
        };
        let write_after_failed = session.track.write_rtp(probe.clone()).await;
        let task_after_failed = frames.receiver_count();
        println!(
            "after Failed, before close: write_rtp {}; video task {}",
            if write_after_failed.is_ok() {
                "Ok"
            } else {
                "Err"
            },
            if task_after_failed > 0 {
                "still running"
            } else {
                "ended"
            }
        );
        // The serve loop's answer to the report: close it (as close_session does)
        session.closing.store(true, Ordering::Relaxed);
        let _ = session.pc.close().await;
        wait_until(
            "the video task ends after close",
            std::time::Duration::from_secs(3),
            || frames.receiver_count() == 0,
        )
        .await;
        let write_after_close = session.track.write_rtp(probe).await;
        println!(
            "after close: write_rtp {}; viewer got {} packets in all",
            if write_after_close.is_ok() {
                "Ok"
            } else {
                "Err"
            },
            packets.load(Ordering::Relaxed)
        );
    }
}
