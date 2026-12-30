//! A transmission, from its source to its end: the frames, the sound, the room and the viewers'
//! sessions. The program can run several, one after the other ([`EncoderSlot`]).
//!
//! What has to be given back is in [`Held`] from the moment there is something to give back, not
//! in the futures of [`Transmission::start`] and [`Transmission::serve`]: those can be dropped
//! wherever they are, and [`Transmission::stop`] still finds everything.

use crate::{
    ADAPTATION_INTERVAL, Adaptation, FRAME_CHANNEL_CAPACITY, Options, SourceKind, StartAudio,
    audio::{AudioSource, SoundThreads},
    encoder_slot::{EncoderSlot, EncoderThread, STOP_LIMIT},
    handshake,
    panel::{Phase, SharedPanel, apply_server_message},
    peer::{STUN_URL, Session, SessionEvents, make_offer},
    signaling::{
        self, OpenRoom, ServerAddr, build_ws_request, connect_host, create_room, http_client,
    },
    tls,
    video::{EncodedFrame, FrameSource, TEST_VIDEO_H264_LEVEL, TEST_VIDEO_PATH, start_test_source},
};
use common::{HostToServer, ServerToHost, SignalMessage, ViewerId, secret::Secret};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use std::{collections::HashMap, future::Future, time::Duration};
use streamer_client::proactive_idr;
use tokio::{
    net::TcpStream,
    sync::broadcast,
    task::{JoinHandle, JoinSet},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};
use webrtc::peer_connection::RTCIceCandidateInit;

/// How long each part but the encoder may take to end (see `encoder_slot::STOP_LIMIT`).
pub const PART_LIMIT: Duration = Duration::from_secs(3);
/// How long the server may take to close the room, within that.
const ROOM_LIMIT: Duration = Duration::from_secs(2);

/// A session with its offer.
type Offered = (String, Session);

/// What a transmission has to give back.
#[derive(Default)]
pub struct Held {
    /// The test file's task
    file: Option<JoinHandle<()>>,
    /// The portal's session until the capture has it
    #[cfg(feature = "screen")]
    pub portal: Option<screen_capture::portal::Opening>,
    /// The encoder, with the capture that feeds it
    pub encoder: Option<EncoderThread>,
    sound: Option<SoundThreads>,
    sessions: HashMap<ViewerId, Session>,
    /// A session being created or closed: a task of its own, so that it is not lost halfway
    changing: JoinSet<Option<Offered>>,
    /// The room being asked for: a task of its own, so that one the server made is not lost
    asking: JoinSet<Result<OpenRoom, String>>,
    room: Option<OpenRoom>,
    server: Option<SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>>,
}

pub struct Transmission {
    slot: EncoderSlot,
    source: Option<FrameSource>,
    audio: Option<AudioSource>,
    stun: Option<&'static str>,
    held: Held,
}

impl Transmission {
    pub fn new(slot: EncoderSlot) -> Self {
        Self {
            slot,
            source: None,
            audio: None,
            stun: Some(STUN_URL),
            held: Held::default(),
        }
    }

    /// Whether [`Self::start`] got as far as having frames to send.
    pub fn has_source(&self) -> bool {
        self.source.is_some()
    }

    /// Starts the source, then the sound. After an error too, [`Self::stop`] gives back what was
    /// started.
    pub async fn start(
        &mut self,
        options: &Options,
        start_audio: Option<StartAudio>,
    ) -> Result<(), String> {
        // No session listens yet, so the first receiver is dropped: sessions subscribe later
        let (frames, _) = broadcast::channel(FRAME_CHANNEL_CAPACITY);
        let source = start_source(options, frames, &self.slot, &mut self.held).await?;
        // Without sound if it cannot start: the video does not depend on it
        if let Some(start) = start_audio {
            match start(source.clock()) {
                Ok((audio, threads)) => {
                    self.audio = Some(audio);
                    self.held.sound = Some(threads);
                }
                Err(e) => eprintln!("audio: {e}: the video goes on, without sound"),
            }
        }
        self.source = Some(source);
        Ok(())
    }

    /// Stops everything, in whatever phase it is, and says what went wrong. The parts end side by
    /// side, each with its own time limit: one that hangs or breaks does not keep the others.
    pub async fn stop(&mut self) -> Vec<String> {
        if let Some(source) = self.source.take() {
            source.ending().begin();
        }
        self.audio = None;
        let Held {
            file,
            #[cfg(feature = "screen")]
            portal,
            encoder,
            sound,
            sessions,
            changing,
            asking,
            room,
            server,
        } = std::mem::take(&mut self.held);
        let mut parts = JoinSet::new();
        if let Some(mut encoder) = encoder {
            // With a limit of its own
            parts.spawn(async move { encoder.stop().await });
        }
        if let Some(file) = file {
            file.abort();
            part(&mut parts, "the test file", async move {
                let _ = file.await;
            });
        }
        #[cfg(feature = "screen")]
        if let Some(portal) = portal {
            part(&mut parts, "the screen's session", portal.stop());
        }
        if let Some(sound) = sound {
            parts.spawn(sound.stop());
        }
        for session in sessions.into_values() {
            part(&mut parts, "a viewer's connection", session.close());
        }
        part(&mut parts, "a viewer's connection", close_all(changing));
        parts.spawn(async move {
            // The room first: its viewers hear that it is over, not that the host is away
            let closed = tokio::time::timeout(ROOM_LIMIT, close_room(asking, room))
                .await
                .unwrap_or(false);
            if let Some(mut server) = server {
                let left = PART_LIMIT - ROOM_LIMIT;
                let _ = tokio::time::timeout(left, server.close()).await;
            }
            closed
                .then_some(())
                .ok_or_else(|| ROOM_NOT_CLOSED.to_owned())
        });
        let mut problems = Vec::new();
        while let Some(ended) = parts.join_next().await {
            match ended {
                Ok(Ok(())) => {}
                Ok(Err(problem)) => problems.push(problem),
                // Its message was printed as it happened
                Err(_) => problems.push("a part of the transmission broke as it ended".to_owned()),
            }
        }
        problems
    }

    /// Creates the room and serves viewers until the server closes (`Ok`), or until something
    /// fails or the screen capture ends on its own (why).
    pub async fn serve(
        &mut self,
        server: &ServerAddr,
        room_secret: &Secret,
        panel: &SharedPanel,
        panel_url: &str,
    ) -> Result<(), String> {
        let source = self.source.as_ref().ok_or("there is nothing to send")?;
        let audio = self.audio.as_ref();
        let Held {
            encoder,
            sessions,
            changing,
            asking,
            room: held_room,
            server: held_server,
            ..
        } = &mut self.held;

        // https and wss share one TLS config (public roots only)
        let tls = if server.tls {
            Some(tls::client_config(&[])?)
        } else {
            None
        };
        let client = http_client(tls.as_ref())?;

        let creating = create_room(&client, &server.rooms_url(), room_secret);
        let server = server.clone();
        asking.spawn(async move {
            Ok(OpenRoom {
                room: creating.await?,
                client,
                server,
            })
        });
        let asked = asking.join_next().await;
        let OpenRoom { room, server, .. } =
            held_room.insert(asked.ok_or("no room")?.map_err(|e| e.to_string())??);
        // The link holds the room id, the only key to the room: shown on the local panel, never
        // written to the terminal or a log
        println!("room created; the viewer link is on the local panel: {panel_url}");

        let request = build_ws_request(server, room)?;
        let ws_stream = connect_host(request, tls.as_ref())
            .await
            .map_err(|e| signaling::connect_error(&e))?;

        let viewer_link = server.room_link(&room.room_id);
        {
            // .lock in
            let mut guard = panel.lock().unwrap();

            guard.phase = Phase::Live { viewer_link };
        } // .lock out

        let (to_server, mut split_stream) = ws_stream.split();
        let split_sink = held_server.insert(to_server);

        // TURN servers from the latest iceServers message, for the next offer (empty: STUN only)
        let mut turn_servers: Vec<common::IceServer> = Vec::new();
        // The sessions' own ICE candidates (trickle). Read only here, at the top of the loop, so a
        // viewer's offer (sent below, in the same pass that creates the session) always goes first.
        let (ice_outbox, mut ice_inbox) = tokio::sync::mpsc::unbounded_channel();
        // Sessions whose connection failed: closed here without waiting for ViewerLeft
        let (failed_outbox, mut failed_inbox) = tokio::sync::mpsc::unbounded_channel();
        let events = SessionEvents {
            ice: ice_outbox,
            failed: failed_outbox,
        };
        // The encoder's rate follows the viewers' links (sources that can change it)
        let mut adaptation = source
            .rate_setter()
            .map(|setter| Adaptation::new(setter, source.pacer_factor()));
        let mut rate_ticks = tokio::time::interval(ADAPTATION_INTERVAL);
        rate_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut proactive_ticks = tokio::time::interval(proactive_idr::POLL_INTERVAL);
        proactive_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            if let Some(adaptation) = &mut adaptation {
                adaptation.room(!sessions.is_empty(), source);
            }
            // A rate change the applier's 1 s interval holds back goes out when it ends, not at the
            // next tick (see `RateApplier`)
            let rate_due = adaptation.as_ref().and_then(Adaptation::due);
            let message = tokio::select! {
                message = split_stream.next() => message,
                _ = rate_ticks.tick(), if adaptation.is_some() => {
                    if let Some(adaptation) = &mut adaptation {
                        adaptation.tick(sessions, source);
                    }
                    continue;
                }
                _ = proactive_ticks.tick(), if adaptation.is_some() && !sessions.is_empty() => {
                    if let Some(adaptation) = &mut adaptation {
                        adaptation.poll_proactive(sessions, source);
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(rate_due.unwrap_or_else(tokio::time::Instant::now)),
                    if rate_due.is_some() => {
                    if let Some(adaptation) = &mut adaptation {
                        adaptation.retry(source);
                    }
                    continue;
                }
                Some(viewer_id) = failed_inbox.recv() => {
                    if let Some(session) = sessions.remove(&viewer_id) {
                        close_session(session, changing).await;
                        println!(
                            "a viewer's connection failed: session closed; active sessions: {}",
                            sessions.len()
                        );
                    }
                    continue;
                }
                Some((viewer_id, signal)) = ice_inbox.recv() => {
                    // A viewer that left gets nothing more. Never printed: candidates carry IPs
                    if !sessions.contains_key(&viewer_id) {
                        continue;
                    }
                    let reply = HostToServer::SignalToViewer { to: viewer_id, message: signal };
                    let Ok(json) = serde_json::to_string(&reply) else { continue };
                    if split_sink.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                why = capture_ended(encoder) => {
                    return Err(format!("screen capture ended: {why}"));
                }
            };
            let Some(message) = message else { break };
            let text = match message {
                Ok(Message::Text(text)) => text,
                Ok(Message::Close(frame)) => {
                    // It is going away, or the room is
                    *held_room = None;
                    if let Some(frame) = frame {
                        println!("the server closed the connection: {}", frame.reason);
                    }
                    break;
                }
                Ok(_) => continue,
                Err(e) => {
                    eprintln!("WebSocket message error: {e}");
                    break;
                }
            };

            let Ok(msg) = serde_json::from_str::<ServerToHost>(&text) else {
                continue;
            };

            handle_viewer_signal(&msg, sessions).await;
            // Credentials for the next viewer's peer connection; never printed
            if let ServerToHost::IceServers { servers } = &msg {
                turn_servers = servers.clone();
            }

            let joined = match &msg {
                ServerToHost::ViewerJoined { viewer_id } => Some(*viewer_id),
                _ => None,
            };

            if let ServerToHost::ViewerLeft { viewer_id } = &msg {
                if let Some(session) = sessions.remove(viewer_id) {
                    close_session(session, changing).await;
                }
                println!("active sessions: {}", sessions.len());
            }

            {
                //.lock in
                let mut guard = panel.lock().unwrap();
                apply_server_message(&mut guard, msg);
            } //.lock out

            if let Some(viewer_id) = joined {
                if let Some(adaptation) = &mut adaptation {
                    adaptation.viewer_joining(source);
                }
                // Before the session subscribes, while the encoder may still be idle
                source.viewer_joining();
                let Some(offer_json) = start_session(
                    viewer_id,
                    sessions,
                    changing,
                    source,
                    audio,
                    self.stun,
                    &turn_servers,
                    &events,
                )
                .await
                else {
                    continue;
                };
                if split_sink
                    .send(Message::Text(offer_json.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                if let Some(session) = sessions.get(&viewer_id) {
                    handshake::mark(&session.handshake, handshake::Phase::OfferSent);
                }
            }
        }
        Ok(())
    }
}

/// The program's end: stops everything, and waits for the encoder however long it takes. From
/// `again` on (another signal) nothing else is waited for, and the encoder has what is left of
/// [`STOP_LIMIT`] since this began: a healthy one ends its frame, and only one that hangs is left
/// running. The error says that it was.
pub async fn stop_before_exit(
    mut transmission: Transmission,
    again: impl Future<Output = &'static str>,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + STOP_LIMIT;
    let encoder = transmission.slot.clone();
    let stopped = async {
        for problem in transmission.stop().await {
            eprintln!("{problem}");
        }
        encoder.free().await;
    };
    let name = tokio::select! {
        () = stopped => return Ok(()),
        name = again => name,
    };
    // Whatever was not told to stop yet is, here
    drop(transmission);
    if encoder.is_free() {
        eprintln!("{name} again: exiting without waiting for the rest");
        return Ok(());
    }
    eprintln!("{name} again: waiting only for the encoder");
    tokio::time::timeout_at(deadline, encoder.free())
        .await
        .map_err(|_| {
            format!(
                "the encoder did not stop within {} s: exiting with it stuck. If the next \
                 transmission does not start, restart the PC",
                STOP_LIMIT.as_secs()
            )
        })
}

/// Runs the end of one part of the transmission, for [`PART_LIMIT`] at most.
fn part(
    parts: &mut JoinSet<Result<(), String>>,
    what: &'static str,
    end: impl Future<Output = ()> + Send + 'static,
) {
    parts.spawn(async move {
        tokio::time::timeout(PART_LIMIT, end)
            .await
            .map_err(|_| format!("{what} did not close in time"))
    });
}

const ROOM_NOT_CLOSED: &str = "the server did not confirm that the room is closed: its link may stay \
                               open for some minutes, without a picture";

/// Closes the room, the one still being asked for too. False if it may still be there.
async fn close_room(
    mut asking: JoinSet<Result<OpenRoom, String>>,
    mut room: Option<OpenRoom>,
) -> bool {
    while let Some(asked) = asking.join_next().await {
        room = asked.ok().and_then(Result::ok);
    }
    match room {
        Some(room) => room.close().await,
        None => true,
    }
}

/// Waits for what was being created or closed, and closes what comes out of it.
async fn close_all(mut changing: JoinSet<Option<Offered>>) {
    while let Some(done) = changing.join_next().await {
        if let Ok(Some((_, session))) = done {
            session.close().await;
        }
    }
}

/// Resolves only if the capture ended on its own (the user stopped sharing, or an error), with the
/// reason.
async fn capture_ended(encoder: &mut Option<EncoderThread>) -> String {
    match encoder {
        Some(encoder) if encoder.ends_all => match encoder.ended().await {
            Ok(()) => "the screen capture stopped".to_owned(),
            Err(e) => e,
        },
        _ => std::future::pending().await,
    }
}

/// Starts the chosen frame source publishing on `frames`.
async fn start_source(
    options: &Options,
    frames: broadcast::Sender<EncodedFrame>,
    slot: &EncoderSlot,
    held: &mut Held,
) -> Result<FrameSource, String> {
    match options.source {
        SourceKind::File => {
            held.file = Some(start_test_source(
                frames.clone(),
                TEST_VIDEO_PATH.to_owned(),
            ));
            Ok(FrameSource::new(frames, None, TEST_VIDEO_H264_LEVEL))
        }
        #[cfg(feature = "vaapi")]
        SourceKind::VaapiTest => {
            let gop = options
                .gop_seconds
                .unwrap_or(crate::video::VAAPI_TEST_GOP_SECONDS);
            let (source, encoder) = crate::video::start_vaapi_test_source(
                slot,
                frames,
                gop,
                options.rate_control(),
                options.pacer_factor(),
                options.allow_unsafe_kernel,
            )
            .await?;
            held.encoder = Some(encoder);
            Ok(source)
        }
        #[cfg(not(feature = "vaapi"))]
        SourceKind::VaapiTest => {
            drop((frames, slot, held));
            Err("this build has no VA-API support; rebuild with --features vaapi".to_owned())
        }
        #[cfg(feature = "screen")]
        SourceKind::Screen => {
            // Before the portal's dialog
            let mode = match options.mode {
                Some(mode) => mode,
                None => crate::mode::ask().await?,
            };
            let gop = options
                .gop_seconds
                .unwrap_or(crate::screen::SCREEN_GOP_SECONDS);
            crate::screen::start_screen_source(
                slot,
                held,
                frames,
                mode,
                gop,
                options.forget_screen,
                options.rate_control(),
                options.pacer_factor(),
                options.allow_unsafe_kernel,
            )
            .await
        }
        #[cfg(not(feature = "screen"))]
        SourceKind::Screen => {
            drop((frames, slot, held));
            Err("this build has no screen capture; rebuild with --features screen".to_owned())
        }
    }
}

/// Passes a viewer's answer or ICE candidate to that viewer's session.
async fn handle_viewer_signal(msg: &ServerToHost, sessions: &mut HashMap<ViewerId, Session>) {
    let ServerToHost::SignalFromViewer { from, message } = msg else {
        return;
    };
    let Some(session) = sessions.get_mut(from) else {
        return;
    };

    match message {
        SignalMessage::Answer { sdp } => session.apply_answer(sdp).await,
        SignalMessage::Ice {
            candidate,
            sdp_mid,
            sdp_mline_index,
            username_fragment,
        } => {
            let init = RTCIceCandidateInit {
                candidate: candidate.clone(),
                sdp_mid: sdp_mid.clone(),
                sdp_mline_index: *sdp_mline_index,
                username_fragment: username_fragment.clone(),
                ..Default::default()
            };
            session.add_remote_candidate(init).await;
        }
        SignalMessage::Offer { .. } => {}
    }
}

/// Closes a session taken out of the map (the viewer left, or its connection failed).
async fn close_session(session: Session, changing: &mut JoinSet<Option<Offered>>) {
    changing.spawn(async move {
        session.close().await;
        None
    });
    changing.join_next().await;
}

/// Creates a session for a new viewer and returns the offer message to send to it.
#[allow(clippy::too_many_arguments)]
async fn start_session(
    viewer_id: ViewerId,
    sessions: &mut HashMap<ViewerId, Session>,
    changing: &mut JoinSet<Option<Offered>>,
    source: &FrameSource,
    audio: Option<&AudioSource>,
    stun: Option<&'static str>,
    turn_servers: &[common::IceServer],
    events: &SessionEvents,
) -> Option<String> {
    let (source, audio, events) = (source.clone(), audio.cloned(), events.clone());
    let turn_servers = turn_servers.to_vec();
    changing.spawn(async move {
        make_offer(source, audio, stun, &turn_servers, viewer_id, events)
            .await
            .ok()
    });
    // Why not is not printed: WebRTC errors can quote the SDP
    let Some(Ok(Some((sdp, session)))) = changing.join_next().await else {
        eprintln!("could not create the offer for a viewer");
        return None;
    };

    sessions.insert(viewer_id, session);
    println!("active sessions: {}", sessions.len());

    let reply = HostToServer::SignalToViewer {
        to: viewer_id,
        message: SignalMessage::Offer { sdp },
    };
    serde_json::to_string(&reply).ok()
}

#[cfg(test)]
mod tests;
