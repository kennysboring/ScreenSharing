mod audio;
#[cfg(all(feature = "audio", feature = "screen"))]
mod captured_sound;
mod feedback;
mod handshake;
mod keyframe;
mod mode;
mod nack_responder;
mod panel;
mod peer;
mod pressure;
mod rtp;
#[cfg(feature = "screen")]
mod screen;
mod sender_report;
mod signaling;
#[cfg(all(feature = "audio", feature = "screen"))]
mod sound_choices;
mod tls;
mod video;

// The pure parts are the library's (see lib.rs)
use streamer_client::{proactive_idr, rate_adapt, send_pacer};

use audio::AudioSource;
use common::secret::Secret;
use common::stop::StopSignals;
use common::{HostToServer, ServerToHost, SignalMessage, ViewerId};
use futures_util::{SinkExt, StreamExt};
use mode::Mode;
use panel::{PANEL_URL, Panel, PanelSound, Phase, SharedPanel, apply_server_message, run_panel};
use peer::{Session, SessionEvents, make_offer};
use signaling::{ServerAddr, build_ws_request, connect_host, create_room, http_client};
use std::{
    collections::{HashMap, HashSet},
    env::args,
    process::ExitCode,
    sync::{Arc, Mutex},
};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;
use video::{
    CaptureClock, EncodedFrame, FrameSource, RateSetter, TEST_VIDEO_H264_LEVEL, TEST_VIDEO_PATH,
    start_test_source,
};
use webrtc::peer_connection::RTCIceCandidateInit;

/// Frames the source can be ahead of the slowest session before that session lags
/// (about 1 s at 30 fps). A lagging session drops frames and waits for the next keyframe.
const FRAME_CHANNEL_CAPACITY: usize = 30;

const USAGE: &str = "usage: streamer-client <https://host[:port] | local-ip:port> \
                     [--source file|vaapi-test|screen] [--mode game|balanced|watch] \
                     [--gop-seconds N] [--forget-screen] [--rate-control cqp|cbr|vbr] \
                     [--bitrate N[k|M]] [--pacer-factor F] [--allow-unsafe-kernel] \
                     [--audio [--audio-exclude PROGRAM]... [--audio-allow PROGRAM]... \
                     [--audio-allow-mic BROWSER]...]";

/// Rate control of the encoding sources, before the encoder crate's type (it only builds with
/// the `vaapi` feature).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateMode {
    /// Fixed QP: the size follows the content
    Cqp,
    /// Constant bit rate (`--bitrate`)
    Cbr,
    /// Variable bit rate with `--bitrate` as the peak (the default: measured smoother than CBR,
    /// within its peak and VBV, on a moving screen)
    Vbr,
}

/// Default rate of CBR and peak of VBR, in every mode. 6 Mbit/s since 2026-12-29: a game in 720p on
/// 5 GHz Wi-Fi had a mean QP of 31.8 with it, 35.5 with 4 Mbit/s, and no frame skipped.
#[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
const DEFAULT_BITRATE: u32 = 6_000_000;
/// Accepted rates; the same as `vaapi_encoder::rate` (level 4 Constrained Baseline: 20 Mbit/s).
const MIN_BITRATE: u32 = 100_000;
const MAX_BITRATE: u32 = 20_000_000;

#[cfg(feature = "vaapi")]
const _: () = assert!(
    MIN_BITRATE == vaapi_encoder::rate::MIN_BITS_PER_SECOND
        && MAX_BITRATE == vaapi_encoder::rate::MAX_BITS_PER_SECOND
);

/// `4000000`, `4000k` or `4M` bits per second, within the accepted range.
fn parse_bitrate(text: &str) -> Result<u32, String> {
    let (digits, unit) = match text.as_bytes().last() {
        Some(b'k' | b'K') => (&text[..text.len() - 1], 1_000),
        Some(b'M' | b'm') => (&text[..text.len() - 1], 1_000_000),
        _ => (text, 1),
    };
    let bps = digits
        .parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(|| format!("--bitrate {text:?}: use bits per second, like 4000000 or 4M"))?;
    if !(MIN_BITRATE..=MAX_BITRATE).contains(&bps) {
        return Err(format!(
            "--bitrate {bps}: must be {MIN_BITRATE}..={MAX_BITRATE} bit/s (the H.264 level \
             allows 20 Mbit/s)"
        ));
    }
    Ok(bps)
}

/// Where the video frames come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    /// The pre-encoded test file, looped (no GPU needed)
    File,
    /// Synthetic frames encoded live by VA-API (build with `--features vaapi`, accepted
    /// kernels only)
    VaapiTest,
    /// The screen through the ScreenCast portal, encoded by VA-API (build with
    /// `--features screen`, accepted kernels only)
    Screen,
}

/// The command line.
#[derive(Debug, PartialEq)]
struct Options {
    addr: String,
    source: SourceKind,
    /// How large the screen is sent (asked on the terminal without it, see `mode`)
    mode: Option<Mode>,
    /// Periodic IDR interval of the VA-API sources (default per source)
    gop_seconds: Option<u32>,
    /// Ask the portal for the screen again instead of restoring the stored choice
    forget_screen: bool,
    /// Rate control of the encoding sources (default VBR)
    rate_mode: Option<RateMode>,
    /// Bits per second: the CBR rate or the VBR peak (default [`DEFAULT_BITRATE`])
    bitrate: Option<u32>,
    /// The sessions' pacing as a multiple of the current rate, for tests (default
    /// [`send_pacer::DEFAULT_PACER_FACTOR`])
    pacer_factor: Option<f64>,
    /// Encode on a kernel that is not accepted (`vaapi_encoder::kernel`), where the VCE may
    /// hang (an explicit override)
    allow_unsafe_kernel: bool,
    /// Send sound too, on a second track: with the file source a test tone, with the screen what
    /// this PC's programs play, less those `audio_capture::rules` keeps out
    audio: bool,
    /// Programs to leave out, by name. These three win over what is stored from the panel, and a
    /// switch in the panel over them
    audio_exclude: Vec<String>,
    /// Programs to capture, by name: those that are out by default, or were turned off
    audio_allow: Vec<String>,
    /// Browsers to capture even while they use the microphone, by name
    audio_allow_mic: Vec<String>,
}

impl Options {
    #[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
    fn pacer_factor(&self) -> f64 {
        self.pacer_factor
            .unwrap_or(send_pacer::DEFAULT_PACER_FACTOR)
    }

    /// The encoder's rate control for these options.
    #[cfg(feature = "vaapi")]
    fn rate_control(&self) -> vaapi_encoder::rate::RateControl {
        use vaapi_encoder::rate::RateControl;
        let bps = self.bitrate.unwrap_or(DEFAULT_BITRATE);
        match self.rate_mode.unwrap_or(RateMode::Vbr) {
            RateMode::Cqp => RateControl::Cqp,
            RateMode::Cbr => RateControl::Cbr {
                bits_per_second: bps,
            },
            RateMode::Vbr => RateControl::Vbr {
                peak_bits_per_second: bps,
            },
        }
    }
}

/// Reads the command line ([`USAGE`]; the first item is the program name).
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut args = args.into_iter().skip(1);
    let addr = args.next().ok_or(USAGE)?;
    let mut options = Options {
        addr,
        source: SourceKind::File,
        mode: None,
        gop_seconds: None,
        forget_screen: false,
        rate_mode: None,
        bitrate: None,
        pacer_factor: None,
        allow_unsafe_kernel: false,
        audio: false,
        audio_exclude: Vec::new(),
        audio_allow: Vec::new(),
        audio_allow_mic: Vec::new(),
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--source" => {
                options.source = match args.next().as_deref() {
                    Some("file") => SourceKind::File,
                    Some("vaapi-test") => SourceKind::VaapiTest,
                    Some("screen") => SourceKind::Screen,
                    other => return Err(format!("unknown source {other:?}\n{USAGE}")),
                }
            }
            "--mode" => {
                let mode = args.next().as_deref().and_then(Mode::from_option);
                options.mode = Some(
                    mode.ok_or_else(|| format!("--mode needs game, balanced or watch\n{USAGE}"))?,
                );
            }
            "--gop-seconds" => {
                let seconds = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| format!("--gop-seconds needs a number of seconds\n{USAGE}"))?;
                options.gop_seconds = Some(seconds);
            }
            "--forget-screen" => options.forget_screen = true,
            "--allow-unsafe-kernel" => options.allow_unsafe_kernel = true,
            "--audio" => options.audio = true,
            "--audio-exclude" | "--audio-allow" | "--audio-allow-mic" => {
                let name = args
                    .next()
                    .filter(|name| !name.starts_with("--"))
                    .ok_or_else(|| format!("{arg} needs a program's name\n{USAGE}"))?;
                match arg.as_str() {
                    "--audio-exclude" => options.audio_exclude.push(name),
                    "--audio-allow" => options.audio_allow.push(name),
                    _ => options.audio_allow_mic.push(name),
                }
            }
            "--rate-control" => {
                options.rate_mode = Some(match args.next().as_deref() {
                    Some("cqp") => RateMode::Cqp,
                    Some("cbr") => RateMode::Cbr,
                    Some("vbr") => RateMode::Vbr,
                    other => return Err(format!("unknown rate control {other:?}\n{USAGE}")),
                });
            }
            "--bitrate" => {
                let text = args
                    .next()
                    .ok_or_else(|| format!("--bitrate needs bits per second\n{USAGE}"))?;
                options.bitrate = Some(parse_bitrate(&text)?);
            }
            "--pacer-factor" => {
                let range = send_pacer::PACER_FACTOR_RANGE;
                let factor = args
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|f| range.contains(f))
                    .ok_or_else(|| {
                        format!(
                            "--pacer-factor needs a number from {} to {}\n{USAGE}",
                            range.start(),
                            range.end()
                        )
                    })?;
                options.pacer_factor = Some(factor);
            }
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if options.forget_screen && options.source != SourceKind::Screen {
        return Err("--forget-screen only applies to --source screen".to_owned());
    }
    if options.mode.is_some() && options.source != SourceKind::Screen {
        return Err("--mode only applies to --source screen".to_owned());
    }
    if options.audio && options.source == SourceKind::VaapiTest {
        return Err("--audio only applies to --source file (a test tone) and screen".to_owned());
    }
    let names = [
        &options.audio_exclude,
        &options.audio_allow,
        &options.audio_allow_mic,
    ];
    if names.iter().any(|names| !names.is_empty())
        && !(options.audio && options.source == SourceKind::Screen)
    {
        return Err(
            "--audio-exclude, --audio-allow and --audio-allow-mic only apply to --source screen \
             --audio"
                .to_owned(),
        );
    }
    if options.source == SourceKind::File {
        for (given, name) in [
            (options.gop_seconds.is_some(), "--gop-seconds"),
            (options.rate_mode.is_some(), "--rate-control"),
            (options.bitrate.is_some(), "--bitrate"),
            (options.pacer_factor.is_some(), "--pacer-factor"),
            (options.allow_unsafe_kernel, "--allow-unsafe-kernel"),
        ] {
            if given {
                return Err(format!(
                    "{name} only applies to the encoding sources (vaapi-test, screen)"
                ));
            }
        }
    }
    if options.rate_mode == Some(RateMode::Cqp) && options.bitrate.is_some() {
        return Err("--bitrate does not apply to --rate-control cqp (fixed QP)".to_owned());
    }
    Ok(options)
}

/// What runs beside the sessions and must be stopped before exiting: the screen capture.
#[derive(Default)]
struct Running {
    #[cfg(feature = "screen")]
    screen: Option<screen::ScreenCapture>,
}

impl Running {
    /// Resolves only if the capture ended on its own (the user stopped sharing, or an error),
    /// with the reason.
    async fn ended(&mut self) -> String {
        #[cfg(feature = "screen")]
        if let Some(screen) = &mut self.screen {
            return match screen.ended().await {
                Ok(()) => "the screen capture stopped".to_owned(),
                Err(e) => e,
            };
        }
        std::future::pending().await
    }

    /// Stops the capture (if still running) and closes the portal session.
    async fn stop(&mut self) {
        #[cfg(feature = "screen")]
        if let Some(screen) = &mut self.screen
            && let Err(e) = screen.stop().await
            && !screen.has_ended_on_its_own()
        {
            eprintln!("screen capture: {e}");
        }
    }
}

/// Starts the chosen frame source publishing on `frames`.
async fn start_source(
    options: &Options,
    frames: broadcast::Sender<EncodedFrame>,
) -> Result<(FrameSource, Running), String> {
    match options.source {
        SourceKind::File => {
            start_test_source(frames.clone(), TEST_VIDEO_PATH.to_owned());
            Ok((
                FrameSource::new(frames, None, TEST_VIDEO_H264_LEVEL),
                Running::default(),
            ))
        }
        #[cfg(feature = "vaapi")]
        SourceKind::VaapiTest => {
            let gop = options.gop_seconds.unwrap_or(video::VAAPI_TEST_GOP_SECONDS);
            video::start_vaapi_test_source(
                frames,
                gop,
                options.rate_control(),
                options.pacer_factor(),
                options.allow_unsafe_kernel,
            )
            .map(|source| (source, Running::default()))
        }
        #[cfg(not(feature = "vaapi"))]
        SourceKind::VaapiTest => {
            drop(frames);
            Err("this build has no VA-API support; rebuild with --features vaapi".to_owned())
        }
        #[cfg(feature = "screen")]
        SourceKind::Screen => {
            // Before the portal's dialog
            let mode = match options.mode {
                Some(mode) => mode,
                None => mode::ask().await?,
            };
            let gop = options.gop_seconds.unwrap_or(screen::SCREEN_GOP_SECONDS);
            let (source, capture) = screen::start_screen_source(
                frames,
                mode,
                gop,
                options.forget_screen,
                options.rate_control(),
                options.pacer_factor(),
                options.allow_unsafe_kernel,
            )
            .await?;
            Ok((
                source,
                Running {
                    screen: Some(capture),
                },
            ))
        }
        #[cfg(not(feature = "screen"))]
        SourceKind::Screen => {
            drop(frames);
            Err("this build has no screen capture; rebuild with --features screen".to_owned())
        }
    }
}

/// What starts the sound of `--audio`, on the clock of the video's frames.
type StartAudio = Box<dyn FnOnce(CaptureClock) -> Result<AudioSource, String>>;

/// Checks what `--audio` asks for before anything starts, the portal's dialog above all: an error
/// here is the command line's, or this build's. With it, what the panel switches.
#[cfg(feature = "audio")]
fn prepare_audio(options: &Options) -> Result<(StartAudio, PanelSound), String> {
    let choices = audio_capture::choices::Choices::new(
        &options.audio_exclude,
        &options.audio_allow,
        &options.audio_allow_mic,
    )?;
    if options.source == SourceKind::Screen {
        #[cfg(feature = "screen")]
        {
            let control = captured_sound::Control::new(choices, sound_choices::Store::from_env());
            let sound: PanelSound = Some(control.clone());
            let start = move |clock| {
                println!("audio: capturing what the programs on this PC play, Discord never");
                captured_sound::start(&control, clock)
            };
            return Ok((Box::new(start), sound));
        }
        #[cfg(not(feature = "screen"))]
        return Err("this build has no screen capture; rebuild with --features screen".to_owned());
    }
    drop(choices);
    let start = |clock| {
        println!("audio: a test tone, 440 Hz on the left and 1000 Hz on the right");
        audio::start_test_tone(clock)
    };
    Ok((Box::new(start), None))
}

#[cfg(not(feature = "audio"))]
fn prepare_audio(_options: &Options) -> Result<(StartAudio, PanelSound), String> {
    Err("this build has no audio; rebuild with --features audio".to_owned())
}

#[tokio::main]
async fn main() -> ExitCode {
    // First: from here on SIGINT and SIGTERM stop the program in order, whatever its phase
    let mut stop = match StopSignals::install() {
        Ok(stop) => stop,
        Err(e) => {
            eprintln!("cannot handle SIGINT/SIGTERM: {e}");
            return ExitCode::FAILURE;
        }
    };
    let options = match parse_args(args()) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let server = match ServerAddr::parse(&options.addr) {
        Ok(server) => server,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let (start_audio, sound) = match options.audio.then(|| prepare_audio(&options)).transpose() {
        Ok(prepared) => prepared.unzip(),
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    // Checked before the source starts, so a missing secret does not open the portal dialog.
    // Never printed.
    let room_secret = match common::secret::from_env() {
        Ok(secret) => secret,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    // Started first so a source that cannot run (a VA-API error, the wrong kernel, a cancelled
    // portal dialog) stops the program before a room is created. No session listens yet, so
    // the first receiver is dropped: sessions subscribe later.
    let (frames_tx, _) = broadcast::channel(FRAME_CHANNEL_CAPACITY);
    // A signal here abandons the start (the mode's menu and the portal's dialog may wait for the
    // user indefinitely).
    // Nothing is encoded yet; the process exits and the portal ends its session with the
    // process's D-Bus connection.
    let started = tokio::select! {
        started = start_source(&options, frames_tx) => started,
        name = stop.recv() => {
            println!("stopping ({name}) before the source started");
            return ExitCode::SUCCESS;
        }
    };
    let (source, mut running) = match started {
        Ok(started) => started,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    // Without sound if it cannot start: the video does not depend on it
    let audio = start_audio.and_then(|start| {
        start(source.clock())
            .inspect_err(|e| eprintln!("audio: {e}: the video goes on, without sound"))
            .ok()
    });

    let code = tokio::select! {
        code = serve(&server, &room_secret, &source, audio.as_ref(), sound.flatten(), &mut running) => code,
        name = stop.recv() => {
            println!("stopping ({name})");
            ExitCode::SUCCESS
        }
    };
    // Every way out (a signal, the server closing, an error) stops the capture and closes the
    // portal session, so the compositor stops sharing. A second signal does not wait for it.
    tokio::select! {
        () = running.stop() => {}
        name = stop.recv() => eprintln!("{name} again: exiting without waiting for the capture"),
    }
    code
}

/// Creates the room and serves viewers until the server closes or the screen capture ends on
/// its own (an error exit). [`main`] stops it on SIGINT or SIGTERM.
async fn serve(
    server: &ServerAddr,
    room_secret: &Secret,
    source: &FrameSource,
    audio: Option<&AudioSource>,
    sound: PanelSound,
    running: &mut Running,
) -> ExitCode {
    let panel: SharedPanel = Arc::new(Mutex::new(Panel {
        phase: Phase::Creating,
        viewers: HashSet::new(),
    }));
    tokio::spawn(run_panel(Arc::clone(&panel), sound));

    // https and wss share one TLS config (public roots only)
    let tls = if server.tls {
        match tls::client_config(&[]) {
            Ok(config) => Some(config),
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    let client = match http_client(tls.as_ref()) {
        Ok(client) => client,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let room = match create_room(&client, &server.rooms_url(), room_secret).await {
        Ok(room) => {
            // The link holds the room id, the only key to the room: shown on the local panel,
            // never written to the terminal or a log
            println!("room created; the viewer link is on the local panel: {PANEL_URL}");
            room
        }
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let request = match build_ws_request(server, &room) {
        Ok(req) => req,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let ws_stream = match connect_host(request, tls.as_ref()).await {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("{}", signaling::connect_error(&e));
            return ExitCode::FAILURE;
        }
    };

    let viewer_link = server.room_link(&room.room_id);
    {
        // .lock in
        let mut guard = panel.lock().unwrap();

        guard.phase = Phase::Live { viewer_link };
    } // .lock out

    let (mut split_sink, mut split_stream) = ws_stream.split();

    let mut sessions: HashMap<ViewerId, Session> = HashMap::new();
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
                    adaptation.tick(&sessions, source);
                }
                continue;
            }
            _ = proactive_ticks.tick(), if adaptation.is_some() && !sessions.is_empty() => {
                if let Some(adaptation) = &mut adaptation {
                    adaptation.poll_proactive(&sessions, source);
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
                    close_session(session).await;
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
            why = running.ended() => {
                eprintln!("screen capture ended: {why}");
                return ExitCode::FAILURE;
            }
        };
        let Some(message) = message else { break };
        let text = match message {
            Ok(Message::Text(text)) => text,
            Ok(Message::Close(frame)) => {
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

        handle_viewer_signal(&msg, &mut sessions).await;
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
                close_session(session).await;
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
                &mut sessions,
                source,
                audio,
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

    ExitCode::SUCCESS
}

/// How often the rate controller takes a sample of each session and decides.
const ADAPTATION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Its statistics line every this many ticks (10 s, like the sessions' lines).
const ADAPTATION_STATS_TICKS: u64 = 10;

/// The encoder's rate following the viewers' links (see `rate_adapt`): the controller, the
/// applier that limits the changes, and each connected session's counters at the last tick.
struct Adaptation {
    setter: RateSetter,
    tuning: rate_adapt::Tuning,
    /// Nobody watching for long enough: everything here starts over
    empty: rate_adapt::EmptyRoom,
    controller: rate_adapt::RateController,
    applier: rate_adapt::RateApplier,
    previous: HashMap<ViewerId, feedback::LinkCounters>,
    started: tokio::time::Instant,
    ticks: u64,
    /// The hold reason last printed since the last rate change (its kind, see
    /// `HoldReason::kind`): a "rate: hold:" line only when it changes
    last_hold: Option<(u8, u8)>,
    /// The encoder's skipped frames at the last tick (see `pressure`)
    last_skipped: u64,
    /// Whether keyframes pass at the pacer's boost (see `RateController::keyframe_boost`)
    keyframe_boost: bool,
    /// The IDR that does not wait for the browser's PLI (see `proactive_idr`), and the instants
    /// the signals line reports
    proactive: proactive_idr::ProactiveIdr,
}

impl Adaptation {
    /// `pacer_factor`: how many times the target the sessions' pacers send (the capacity
    /// memory turns what the link delivered into a target through it).
    fn new(setter: RateSetter, pacer_factor: Option<f64>) -> Self {
        let default = rate_adapt::Tuning::default();
        let tuning = rate_adapt::Tuning {
            sending_factor: pacer_factor.unwrap_or(default.sending_factor),
            ..default
        };
        Self {
            controller: Self::controller(&setter, tuning),
            applier: rate_adapt::RateApplier::new(setter.ceiling_bps),
            setter,
            tuning,
            empty: rate_adapt::EmptyRoom::default(),
            previous: HashMap::new(),
            started: tokio::time::Instant::now(),
            ticks: 0,
            last_hold: None,
            last_skipped: 0,
            keyframe_boost: true,
            proactive: proactive_idr::ProactiveIdr::new(tuning.proactive_idr),
        }
    }

    fn controller(setter: &RateSetter, tuning: rate_adapt::Tuning) -> rate_adapt::RateController {
        rate_adapt::RateController::new(rate_adapt::FLOOR_1080P30_BPS, setter.ceiling_bps, tuning)
    }

    /// Whether anyone is here now: every pass of the serve loop, so at least once a second.
    fn room(&mut self, occupied: bool, source: &FrameSource) {
        if self.empty.update(occupied, self.started.elapsed()) {
            self.start_over(source);
        }
    }

    /// A viewer is joining, before anything is done for it: if the room was empty for long enough,
    /// the lower rate goes to the encoder ahead of its warm-up, and the new session finds it in the
    /// pacer. The count of the empty time starts again either way.
    fn viewer_joining(&mut self, source: &FrameSource) {
        self.room(false, source);
        self.room(true, source);
    }

    /// As in a new stream: the start's rate at once in the encoder and the pacers, a new controller
    /// (its fast start available, nothing remembered) and nothing left of the old sessions.
    fn start_over(&mut self, source: &FrameSource) {
        self.controller = Self::controller(&self.setter, self.tuning);
        let (from, to) = (self.applier.applied_bps(), self.controller.target_bps());
        println!(
            "rate: nobody watching for {} s: starting over, {} → {} kbit/s",
            rate_adapt::EmptyRoom::STARTS_OVER.as_secs(),
            from / 1000,
            to / 1000
        );
        (self.setter.set)(to);
        self.keyframe_boost = true;
        source.rate_changed(to, true);
        self.applier = rate_adapt::RateApplier::new(to);
        self.previous.clear();
        self.proactive = proactive_idr::ProactiveIdr::new(self.tuning.proactive_idr);
        self.last_hold = None;
        self.last_skipped = source.frames_skipped();
    }

    /// Every [`proactive_idr::POLL_INTERVAL`]: each session's counters, then the proactive IDR
    /// if it is time.
    fn poll_proactive(&mut self, sessions: &HashMap<ViewerId, Session>, source: &FrameSource) {
        let clock = self.started.into_std();
        let now = self.started.elapsed();
        for (id, session) in sessions {
            if session.closing.load(std::sync::atomic::Ordering::Relaxed) {
                continue;
            }
            let counters = feedback::snapshot(&session.link);
            if let Some(totals) = feedback::proactive_totals(&counters, clock) {
                self.proactive.observe(id.0, now, totals);
            }
        }
        let pressure = source.pressure();
        let wait = pressure.max_wait(std::time::Instant::now());
        let last_idr = pressure
            .last_idr()
            .map(|at| at.saturating_duration_since(clock));
        if let Some(trigger) = self.proactive.poll(now, wait, last_idr) {
            println!("{trigger}");
            source
                .keyframe_requester()
                .request(video::KeyframeReason::Proactive);
        }
    }

    /// When a change the applier holds back may go (see `RateApplier::due_at`).
    fn due(&self) -> Option<tokio::time::Instant> {
        self.applier.due_at().map(|at| self.started + at)
    }

    /// The change the applier held back, now that its interval is over.
    fn retry(&mut self, source: &FrameSource) {
        if let Some(change) = self.applier.retry(self.started.elapsed()) {
            self.apply(&change, source);
        }
    }

    fn apply(&mut self, change: &rate_adapt::RateChange, source: &FrameSource) {
        self.last_hold = None;
        println!("{change}");
        (self.setter.set)(change.to_bps);
        // The sessions' buckets follow the encoder's rate
        source.rate_changed(change.to_bps, self.keyframe_boost);
    }

    /// One sample per connected session, the decision, and the change it brings, if any.
    fn tick(&mut self, sessions: &HashMap<ViewerId, Session>, source: &FrameSource) {
        // The counters up to now, for the marks in the signals line
        self.poll_proactive(sessions, source);
        let now = self.started.elapsed();
        let clock = self.started.into_std();
        // This tick's samples, for the signals line
        let mut observed = Vec::new();
        for (id, session) in sessions {
            if session.closing.load(std::sync::atomic::Ordering::Relaxed) {
                continue;
            }
            let current = feedback::snapshot(&session.link);
            // Not connected yet: it joins the calculation with its first packets
            if current.packets_sent == 0 {
                continue;
            }
            let previous = self.previous.insert(*id, current).unwrap_or(current);
            let sample = feedback::sample_between(&previous, &current, now, clock);
            observed.push((id.0, sample, self.proactive.take_marks(id.0)));
            self.controller.observe(id.0, sample);
        }
        observed.sort_unstable_by_key(|&(id, ..)| id);
        // A session that closed (or is closing) leaves the calculation
        let gone: Vec<ViewerId> = self
            .previous
            .keys()
            .filter(|id| {
                sessions
                    .get(id)
                    .is_none_or(|s| s.closing.load(std::sync::atomic::Ordering::Relaxed))
            })
            .copied()
            .collect();
        for id in gone {
            self.previous.remove(&id);
            self.controller.forget(id.0);
            self.proactive.forget(id.0);
        }
        // Frames skipped for the queues since the last tick: the low rate is the link's
        let skipped = source.frames_skipped();
        if skipped > self.last_skipped {
            self.controller.encoder_skipped();
        }
        self.last_skipped = skipped;
        let decision = self.controller.tick(now);
        // What the controller decided from, every second, for the replay
        if !observed.is_empty() {
            let wait = source.pressure().max_wait(std::time::Instant::now());
            println!("{}", self.controller.signals_line(wait, &observed));
        }
        let boost = self.controller.keyframe_boost();
        if boost != self.keyframe_boost {
            self.keyframe_boost = boost;
            println!(
                "rate: keyframes {}",
                if boost {
                    "at the pacer's boost again (RTT clean)"
                } else {
                    "at the pacer's sustained rate (RTT 50 ms or more over its baseline)"
                }
            );
            source.rate_changed(self.applier.applied_bps(), boost);
        }
        if let Some(change) = self.applier.update(now, &decision) {
            self.apply(&change, source);
        }
        if let Some(why) = decision.fast_start_over {
            println!(
                "rate: fast start over at {} kbit/s: {why}",
                decision.target_bps / 1000
            );
        }
        if let Some(c) = decision.capacity {
            println!(
                "rate: capacity: viewer got {:.0} kbit/s (sent {:.0}, {:.1}% lost over 2 s); the \
                 climb stops at {:.0} kbit/s until a probe passes or a congestion measures it again",
                c.delivered_bps / 1000.0,
                c.sent_bps / 1000.0,
                c.lost * 100.0,
                c.cap_bps / 1000.0
            );
        }
        if let Some(d) = decision.discarded {
            println!(
                "rate: capacity discarded: viewer {}: the next RTT is {} ms (lowest {} ms), no queue \
                 behind the decrease: {}",
                d.viewer,
                d.next.as_millis(),
                d.baseline.as_millis(),
                d.cap_bps.map_or("no cap".to_owned(), |cap| format!(
                    "the climb stops at {:.0} kbit/s, as before",
                    cap / 1000.0
                ))
            );
        }
        if let rate_adapt::Action::Undone(u) = decision.action {
            println!(
                "rate: decrease undone after {:.1} s: viewer {}: the RTT of {} ms stood alone, the \
                 next is {} ms (lowest {} ms), nothing lost: {:.0} -> {} kbit/s, the capacity as before",
                u.after.as_secs_f64(),
                u.viewer,
                u.peak.as_millis(),
                u.next.as_millis(),
                u.baseline.as_millis(),
                u.from_bps / 1000.0,
                decision.target_bps / 1000
            );
        }
        if let Some(ago) = decision.stays {
            println!(
                "rate: this decrease stays whatever the next RTT: another was undone {:.0} s ago",
                ago.as_secs_f64()
            );
        }
        match decision.probe {
            Some(rate_adapt::ProbeEvent::Started {
                from_bps,
                to_bps,
                quiet,
                lenient,
            }) => println!(
                "rate: probe: {:.0} -> {:.0} kbit/s, after {:.0} s quiet at the capacity cap{}",
                from_bps / 1000.0,
                to_bps / 1000.0,
                quiet.as_secs_f64(),
                if lenient {
                    " (lenient: too long at the cap, single RTT peaks do not count)"
                } else {
                    ""
                }
            ),
            Some(rate_adapt::ProbeEvent::PutOff { cause, quiet }) => println!(
                "rate: probe put off after {:.0} s quiet at the capacity cap: {}",
                quiet.as_secs_f64(),
                cause.map_or("no longer at the cap".to_owned(), |(viewer, signal)| {
                    format!("viewer {viewer}: {signal}")
                })
            ),
            Some(rate_adapt::ProbeEvent::Passed {
                to_bps,
                delivered_bps,
            }) => println!(
                "rate: probe passed at {:.0} kbit/s (viewers got {:.0}): the capacity cap is \
                 gone, climbing",
                to_bps / 1000.0,
                delivered_bps / 1000.0
            ),
            Some(rate_adapt::ProbeEvent::Failed {
                viewer,
                signal,
                back_to_bps,
                capacity,
                next_wait,
            }) => println!(
                "rate: probe failed (viewer {viewer}: {}): back to {:.0} kbit/s{}; the next \
                 after {:.0} s quiet at the cap",
                signal.map_or("no verdict in time".to_owned(), |s| s.to_string()),
                back_to_bps / 1000.0,
                if capacity.is_some() {
                    ", capacity measured"
                } else {
                    ""
                },
                next_wait.as_secs_f64()
            ),
            None => {}
        }
        match decision.silence {
            Some(rate_adapt::SilenceEvent::Ignored { viewer }) => {
                println!("rate: viewer {viewer} silent, ignored")
            }
            Some(rate_adapt::SilenceEvent::Back { viewer }) => {
                println!("rate: viewer {viewer} heard again, back in")
            }
            None => {}
        }
        // Why the target is not moving, once per change of reason between rate changes
        if let Some(hold) = decision.hold
            && self.last_hold != Some(hold.kind())
        {
            self.last_hold = Some(hold.kind());
            println!("rate: hold: {hold}");
        }
        match decision.floor {
            Some(rate_adapt::FloorEvent::Entered { viewer, signal }) => println!(
                "rate: congested at the floor ({} kbit/s): viewer {viewer}: {signal}",
                rate_adapt::FLOOR_1080P30_BPS / 1000
            ),
            Some(rate_adapt::FloorEvent::Left { after }) => println!(
                "rate: no longer congested at the floor, after {:.1} s",
                after.as_secs_f64()
            ),
            None => {}
        }
        match decision.freeze {
            Some(rate_adapt::FreezeEvent::Started { sent_bps }) => println!(
                "rate: application-limited (sending {:.0} kbit/s, under half the {} kbit/s \
                 target): target and climb cap held",
                sent_bps / 1000.0,
                decision.target_bps / 1000
            ),
            Some(rate_adapt::FreezeEvent::Movement) => {
                println!("rate: application-limited ended: the stream fills the target again")
            }
            Some(rate_adapt::FreezeEvent::Congestion) => {
                println!("rate: application-limited ended: a viewer is congested")
            }
            Some(rate_adapt::FreezeEvent::Expired) => println!(
                "rate: application-limited for 60 s: target back to at most {} kbit/s",
                rate_adapt::FREEZE_EXPIRY_BPS / 1000
            ),
            None => {}
        }
        self.ticks += 1;
        if self.ticks.is_multiple_of(ADAPTATION_STATS_TICKS) {
            println!(
                "rate: target {} kbit/s{}; congested at the floor {:.0} s in total{}",
                decision.target_bps / 1000,
                if self.controller.is_frozen() {
                    " (application-limited, held)"
                } else {
                    ""
                },
                self.controller.congested_at_floor(now).as_secs_f64(),
                if self.controller.is_congested_at_floor() {
                    " (now)"
                } else {
                    ""
                }
            );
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
async fn close_session(session: Session) {
    // Before closing: the video task's next write fails, and that is its end
    session
        .closing
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = session.pc.close().await;
}

/// Creates a session for a new viewer and returns the offer message to send to it.
async fn start_session(
    viewer_id: ViewerId,
    sessions: &mut HashMap<ViewerId, Session>,
    source: &FrameSource,
    audio: Option<&AudioSource>,
    turn_servers: &[common::IceServer],
    events: &SessionEvents,
) -> Option<String> {
    let offer = make_offer(
        source.clone(),
        audio.cloned(),
        turn_servers,
        viewer_id,
        events.clone(),
    );
    let (sdp, session) = match offer.await {
        Ok(pair) => pair,
        // Not printed: WebRTC errors can quote the SDP
        Err(_) => {
            eprintln!("could not create the offer for a viewer");
            return None;
        }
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
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, String> {
        parse_args(
            std::iter::once("streamer-client")
                .chain(args.iter().copied())
                .map(String::from),
        )
    }

    fn options(source: SourceKind) -> Options {
        Options {
            addr: "127.0.0.1:3000".to_owned(),
            source,
            mode: None,
            gop_seconds: None,
            forget_screen: false,
            rate_mode: None,
            bitrate: None,
            pacer_factor: None,
            allow_unsafe_kernel: false,
            audio: false,
            audio_exclude: Vec::new(),
            audio_allow: Vec::new(),
            audio_allow_mic: Vec::new(),
        }
    }

    /// An adaptation at 6 Mbit/s, its source, and what reached the encoder, in order.
    struct Stream {
        adaptation: Adaptation,
        source: FrameSource,
        encoder: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Stream {
        fn new() -> Self {
            let encoder = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (rates, warm) = (encoder.clone(), encoder.clone());
            let setter = RateSetter {
                ceiling_bps: 6_000_000,
                set: std::sync::Arc::new(move |bps| {
                    rates.lock().unwrap().push(format!("rate {bps}"));
                }),
            };
            let (frames, _) = tokio::sync::broadcast::channel(1);
            let source = FrameSource::new(frames, None, 40)
                .with_pacing(Some(6_000_000), 30, 1.3)
                .with_warm_up(std::sync::Arc::new(move || {
                    warm.lock().unwrap().push("warm-up".to_owned());
                }));
            Self {
                adaptation: Adaptation::new(setter, None),
                source,
                encoder,
            }
        }

        /// A viewer watches for `seconds`, its picture filling 0.9 of the target; `rtt_ms` each
        /// second.
        async fn watched(&mut self, seconds: u32, rtt_ms: impl Fn(u32) -> u64) {
            for t in 0..seconds {
                tokio::time::advance(std::time::Duration::from_secs(1)).await;
                self.adaptation.room(true, &self.source);
                let a = &mut self.adaptation;
                let now = a.started.elapsed();
                let bytes = u64::from(a.controller.target_bps()) * 9 / 80;
                let sample = rate_adapt::Sample {
                    at: now,
                    packets_sent: bytes / 1_200,
                    bytes_sent: bytes,
                    new_report: true,
                    rtt: Some(std::time::Duration::from_millis(rtt_ms(t))),
                    report_loss: Some(0.0),
                    ..rate_adapt::Sample::default()
                };
                a.controller.observe(7, sample);
                let decision = a.controller.tick(now);
                if let Some(change) = a.applier.update(now, &decision) {
                    a.apply(&change, &self.source);
                }
            }
            self.adaptation.controller.forget(7);
            self.adaptation.room(false, &self.source);
            self.encoder.lock().unwrap().clear();
        }

        /// Nobody for `seconds`, the serve loop's ticks going on.
        async fn empty(&mut self, seconds: u32) {
            let nobody = HashMap::new();
            for _ in 0..seconds {
                tokio::time::advance(std::time::Duration::from_secs(1)).await;
                self.adaptation.room(false, &self.source);
                self.adaptation.tick(&nobody, &self.source);
            }
        }

        /// As the serve loop does when a viewer joins.
        fn joins(&mut self) {
            self.adaptation.viewer_joining(&self.source);
            self.source.viewer_joining();
        }

        fn encoder(&self) -> Vec<String> {
            self.encoder.lock().unwrap().clone()
        }

        /// The rate a session that starts now paces for, bit/s.
        fn pacer_bps(&self) -> f64 {
            let pacing = self.source.pacing().expect("paced");
            let now = *pacing.borrow();
            now.bytes_per_second * 8.0 / 1.3
        }
    }

    const RTT: fn(u32) -> u64 = |_| 20;

    #[tokio::test(start_paused = true)]
    async fn test_who_comes_back_at_29_s_finds_the_rate_where_it_was() {
        let mut s = Stream::new();
        s.watched(14, RTT).await;
        s.empty(29).await;
        s.joins();
        assert_eq!(s.adaptation.applier.applied_bps(), 6_000_000);
        assert_eq!(s.encoder(), ["warm-up"]);
        assert!((s.pacer_bps() - 6e6).abs() < 1.0);
        assert_eq!(s.source.target_rate().get(), Some(6_000_000));
    }

    /// At 31 s everything is at the start before the encoder's warm-up, so before any frame of the
    /// new viewer; also with no tick of the serve loop since the viewer left.
    #[tokio::test(start_paused = true)]
    async fn test_who_comes_back_at_31_s_starts_over() {
        for ticks in [true, false] {
            let mut s = Stream::new();
            s.watched(14, RTT).await;
            assert_eq!(s.adaptation.applier.applied_bps(), 6_000_000);
            if ticks {
                s.empty(31).await;
                assert_eq!(s.encoder(), ["rate 1500000"], "while still empty");
            } else {
                tokio::time::advance(std::time::Duration::from_secs(31)).await;
            }
            s.joins();
            assert_eq!(s.encoder(), ["rate 1500000", "warm-up"]);
            assert!((s.pacer_bps() - 1.5e6).abs() < 1.0);
            assert_eq!(s.source.target_rate().get(), Some(1_500_000));
            // The fast start again: 4.5 Mbit/s in 6 s
            s.watched(7, RTT).await;
            assert!(s.adaptation.applier.applied_bps() >= 4_500_000);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_coming_and_going_counts_the_empty_time_from_zero() {
        let mut s = Stream::new();
        s.watched(14, RTT).await;
        for _ in 0..5 {
            s.empty(20).await;
            // In and out between two ticks: a session that never sent anything
            s.joins();
            s.adaptation.room(false, &s.source);
        }
        assert!(s.encoder().iter().all(|e| e == "warm-up"));
        assert_eq!(s.adaptation.applier.applied_bps(), 6_000_000);
        s.empty(29).await;
        assert_eq!(s.adaptation.applier.applied_bps(), 6_000_000);
        // Once, however long it stays empty after that
        s.encoder.lock().unwrap().clear();
        s.empty(120).await;
        assert_eq!(s.encoder(), ["rate 1500000"]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_starting_over_remembers_nothing() {
        let mut s = Stream::new();
        // A queue: a decrease, a capacity, no fast start left
        s.watched(12, |t| if t < 8 { 20 } else { 300 }).await;
        let fresh = Stream::new().adaptation;
        let state = |a: &Adaptation| format!("{:?}", a.controller);
        assert!(state(&s.adaptation).contains("capacity: Some"));
        s.adaptation.keyframe_boost = false;
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        s.joins();
        assert_eq!(state(&s.adaptation), state(&fresh));
        assert!(s.adaptation.previous.is_empty());
        assert!(s.adaptation.keyframe_boost && s.adaptation.due().is_none());
        // Nobody ever came: nothing to start over, and nothing said
        let mut s = Stream::new();
        s.adaptation.room(false, &s.source);
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        s.adaptation.room(false, &s.source);
        assert!(s.encoder().is_empty());
    }

    #[test]
    fn test_allow_unsafe_kernel_only_for_the_encoding_sources() {
        for source in ["screen", "vaapi-test"] {
            let parsed = parse(&[
                "127.0.0.1:3000",
                "--source",
                source,
                "--allow-unsafe-kernel",
            ])
            .expect("valid");
            assert!(parsed.allow_unsafe_kernel, "{source}");
        }
        assert!(
            !options(SourceKind::Screen).allow_unsafe_kernel,
            "off by default"
        );
        let file = parse(&["127.0.0.1:3000", "--allow-unsafe-kernel"]).unwrap_err();
        assert!(
            file.contains("only applies to the encoding sources"),
            "{file}"
        );
    }

    #[test]
    fn test_mode_is_for_the_screen_and_one_of_three() {
        let screen =
            |more: &[&str]| parse(&[&["127.0.0.1:3000", "--source", "screen"][..], more].concat());
        assert_eq!(screen(&[]).expect("asked later").mode, None);
        for (name, mode) in [
            ("game", Mode::Game),
            ("balanced", Mode::Balanced),
            ("watch", Mode::Watch),
        ] {
            assert_eq!(screen(&["--mode", name]).expect("valid").mode, Some(mode));
        }
        for wrong in [&["--mode"][..], &["--mode", "1"], &["--mode", "--audio"]] {
            let refused = screen(wrong).unwrap_err();
            assert!(
                refused.contains("--mode needs game, balanced or watch"),
                "{refused}"
            );
        }
        for source in ["file", "vaapi-test"] {
            let args = ["127.0.0.1:3000", "--mode", "game", "--source", source];
            let refused = parse(&args).unwrap_err();
            assert!(refused.contains("only applies to --source screen"));
        }
    }

    /// 6 Mbit/s without `--bitrate`, and up to 20 with it, whatever the mode.
    #[cfg(feature = "vaapi")]
    #[test]
    fn test_the_mode_does_not_change_the_bitrate() {
        for mode in ["game", "balanced", "watch"] {
            let peak = |more: &[&str]| {
                let args = ["127.0.0.1:3000", "--source", "screen", "--mode", mode];
                let options = parse(&[&args[..], more].concat()).expect("valid");
                options.rate_control().peak_bits_per_second()
            };
            assert_eq!(peak(&[]), Some(6_000_000));
            assert_eq!(peak(&["--bitrate", "4M"]), Some(4_000_000));
            assert_eq!(peak(&["--bitrate", "8M"]), Some(8_000_000));
            assert_eq!(peak(&["--bitrate", "20M"]), Some(20_000_000));
        }
    }

    #[test]
    fn test_audio_is_off_by_default_and_for_the_file_and_the_screen() {
        assert!(!parse(&["127.0.0.1:3000"]).expect("valid").audio);
        for args in [
            &["127.0.0.1:3000", "--audio"][..],
            &["127.0.0.1:3000", "--audio", "--source", "file"],
            &["127.0.0.1:3000", "--audio", "--source", "screen"],
        ] {
            assert!(parse(args).expect("valid").audio);
        }
        let refused = parse(&["127.0.0.1:3000", "--source", "vaapi-test", "--audio"]).unwrap_err();
        assert!(refused.contains("--audio only applies"), "{refused}");
    }

    #[test]
    fn test_programs_are_chosen_by_name_only_for_the_screens_sound() {
        let screen = ["127.0.0.1:3000", "--source", "screen"];
        let with = |more: &[&str]| parse(&[&screen[..], more].concat());
        let options = with(&[
            "--audio",
            "--audio-allow",
            "firefox",
            "--audio-allow-mic",
            "obs",
            "--audio-allow",
            "brave",
            "--audio-exclude",
            "mpv",
        ])
        .expect("valid");
        assert_eq!(options.audio_exclude, ["mpv"]);
        assert_eq!(options.audio_allow, ["firefox", "brave"]);
        assert_eq!(options.audio_allow_mic, ["obs"]);
        for option in ["--audio-exclude", "--audio-allow", "--audio-allow-mic"] {
            for missing in [&["--audio", option][..], &[option, "--audio"]] {
                let refused = with(missing).unwrap_err();
                assert!(refused.contains("needs a program's name"), "{refused}");
            }
            let silent = with(&[option, "firefox"]).unwrap_err();
            let file = parse(&["127.0.0.1:3000", "--audio", option, "firefox"]).unwrap_err();
            for refused in [silent, file] {
                assert!(
                    refused.contains("only apply to --source screen"),
                    "{refused}"
                );
            }
        }
    }

    #[cfg(all(feature = "audio", feature = "screen"))]
    #[test]
    fn test_discord_cannot_be_allowed_and_the_refusal_comes_before_the_portal() {
        for option in ["--audio-allow", "--audio-allow-mic"] {
            let args = [
                "127.0.0.1:3000",
                "--source",
                "screen",
                "--audio",
                option,
                "Vesktop",
            ];
            let options = parse(&args).expect("the names are checked next");
            let refused = prepare_audio(&options).err().expect("refused");
            assert!(refused.contains("never captured"), "{refused}");
        }
    }

    #[cfg(not(feature = "audio"))]
    #[test]
    fn test_audio_needs_the_feature() {
        let refused = prepare_audio(&options(SourceKind::File)).err();
        assert!(refused.is_some_and(|e| e.contains("--features audio")));
    }

    #[test]
    fn test_pacer_factor_is_read_within_its_range_for_encoding_sources() {
        let parsed = parse(&[
            "127.0.0.1:3000",
            "--source",
            "vaapi-test",
            "--pacer-factor",
            "1.5",
        ])
        .expect("valid");
        assert_eq!(parsed.pacer_factor, Some(1.5));
        assert_eq!(
            options(SourceKind::Screen).pacer_factor(),
            1.3,
            "the default"
        );
        for bad in ["0.5", "4.5", "x", "NaN"] {
            let refused = parse(&[
                "127.0.0.1:3000",
                "--source",
                "screen",
                "--pacer-factor",
                bad,
            ]);
            assert!(refused.is_err(), "{bad}");
        }
        let file = parse(&["127.0.0.1:3000", "--pacer-factor", "2"]).unwrap_err();
        assert!(
            file.contains("only applies to the encoding sources"),
            "{file}"
        );
    }

    #[test]
    fn test_parse_args_reads_the_rate_control() {
        assert_eq!(
            parse(&[
                "127.0.0.1:3000",
                "--source",
                "screen",
                "--rate-control",
                "cbr",
                "--bitrate",
                "6M"
            ]),
            Ok(Options {
                rate_mode: Some(RateMode::Cbr),
                bitrate: Some(6_000_000),
                ..options(SourceKind::Screen)
            })
        );
        assert_eq!(
            parse(&[
                "127.0.0.1:3000",
                "--source",
                "vaapi-test",
                "--rate-control",
                "cqp"
            ]),
            Ok(Options {
                rate_mode: Some(RateMode::Cqp),
                ..options(SourceKind::VaapiTest)
            })
        );
    }

    #[test]
    fn test_parse_args_rejects_bad_rate_options() {
        for bad in [
            &["--source", "screen", "--rate-control", "abr"][..],
            &["--source", "screen", "--rate-control"],
            &["--source", "screen", "--bitrate"],
            &["--source", "screen", "--bitrate", "21M"],
            &[
                "--source",
                "screen",
                "--rate-control",
                "cqp",
                "--bitrate",
                "4M",
            ],
            &["--rate-control", "vbr"],
            &["--bitrate", "4M"],
        ] {
            let args: Vec<&str> = std::iter::once("127.0.0.1:3000")
                .chain(bad.iter().copied())
                .collect();
            assert!(parse(&args).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_parse_bitrate() {
        assert_eq!(parse_bitrate("4000000"), Ok(4_000_000));
        assert_eq!(parse_bitrate("2500k"), Ok(2_500_000));
        assert_eq!(parse_bitrate("4M"), Ok(4_000_000));
        assert_eq!(parse_bitrate("20M"), Ok(MAX_BITRATE));
        assert_eq!(parse_bitrate("100k"), Ok(MIN_BITRATE));
        for bad in [
            "", "M", "4.5M", "-4M", "99999", "20000001", "5000M", "4G", "x",
        ] {
            assert!(parse_bitrate(bad).is_err(), "{bad}");
        }
    }

    #[cfg(feature = "vaapi")]
    #[test]
    fn test_rate_control_defaults_to_vbr_at_6_mbit() {
        use vaapi_encoder::rate::RateControl;
        assert_eq!(
            options(SourceKind::Screen).rate_control(),
            RateControl::Vbr {
                peak_bits_per_second: 6_000_000
            }
        );
        assert_eq!(
            Options {
                rate_mode: Some(RateMode::Cbr),
                bitrate: Some(2_000_000),
                ..options(SourceKind::Screen)
            }
            .rate_control(),
            RateControl::Cbr {
                bits_per_second: 2_000_000
            }
        );
    }

    #[test]
    fn test_parse_args_defaults_to_the_file_source() {
        assert_eq!(parse(&["127.0.0.1:3000"]), Ok(options(SourceKind::File)));
    }

    #[test]
    fn test_parse_args_reads_the_source() {
        for (name, kind) in [
            ("vaapi-test", SourceKind::VaapiTest),
            ("file", SourceKind::File),
            ("screen", SourceKind::Screen),
        ] {
            assert_eq!(
                parse(&["127.0.0.1:3000", "--source", name]),
                Ok(options(kind))
            );
        }
    }

    #[test]
    fn test_parse_args_reads_the_screen_options() {
        assert_eq!(
            parse(&[
                "127.0.0.1:3000",
                "--source",
                "screen",
                "--gop-seconds",
                "3",
                "--forget-screen"
            ]),
            Ok(Options {
                gop_seconds: Some(3),
                forget_screen: true,
                ..options(SourceKind::Screen)
            })
        );
        assert_eq!(
            parse(&[
                "127.0.0.1:3000",
                "--gop-seconds",
                "1",
                "--source",
                "vaapi-test"
            ]),
            Ok(Options {
                gop_seconds: Some(1),
                ..options(SourceKind::VaapiTest)
            })
        );
    }

    #[test]
    fn test_parse_args_rejects_options_for_the_wrong_source() {
        assert!(parse(&["127.0.0.1:3000", "--forget-screen"]).is_err());
        assert!(
            parse(&[
                "127.0.0.1:3000",
                "--source",
                "vaapi-test",
                "--forget-screen"
            ])
            .is_err()
        );
        assert!(
            parse(&["127.0.0.1:3000", "--gop-seconds", "4"]).is_err(),
            "file source"
        );
    }

    #[test]
    fn test_parse_args_rejects_bad_input() {
        assert!(parse(&[]).is_err(), "missing address");
        assert!(
            parse(&["127.0.0.1:3000", "--source"]).is_err(),
            "missing source"
        );
        assert!(parse(&["127.0.0.1:3000", "--source", "camera"]).is_err());
        assert!(parse(&["127.0.0.1:3000", "--verbose"]).is_err());
        assert!(parse(&["127.0.0.1:3000", "--source", "screen", "--gop-seconds"]).is_err());
        assert!(parse(&["127.0.0.1:3000", "--source", "screen", "--gop-seconds", "x"]).is_err());
        assert!(
            parse(&[
                "127.0.0.1:3000",
                "--source",
                "screen",
                "--gop-seconds",
                "-1"
            ])
            .is_err()
        );
    }

    #[cfg(not(feature = "vaapi"))]
    #[tokio::test]
    async fn test_vaapi_source_needs_the_feature() {
        let (frames, _) = broadcast::channel(1);
        let err = start_source(&options(SourceKind::VaapiTest), frames)
            .await
            .err();
        assert!(err.is_some_and(|e| e.contains("--features vaapi")));
    }

    #[cfg(not(feature = "screen"))]
    #[tokio::test]
    async fn test_screen_source_needs_the_feature() {
        let (frames, _) = broadcast::channel(1);
        let err = start_source(&options(SourceKind::Screen), frames)
            .await
            .err();
        assert!(err.is_some_and(|e| e.contains("--features screen")));
    }
}
