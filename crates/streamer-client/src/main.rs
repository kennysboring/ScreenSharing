mod app;
mod audio;
#[cfg(all(feature = "audio", feature = "screen"))]
mod captured_sound;
mod connection_owner;
mod desk;
mod encoder_slot;
mod feedback;
mod handshake;
mod hidden;
mod kept_file;
mod keyframe;
mod log_file;
mod mode;
mod nack_responder;
mod panel;
mod peer;
mod pressure;
mod rtp;
#[cfg(feature = "screen")]
mod screen;
mod sender_report;
mod settings;
mod signaling;
mod single_instance;
#[cfg(all(feature = "audio", feature = "screen"))]
mod sound_choices;
mod tls;
mod transmission;
mod trouble;
mod video;

// The pure parts are the library's (see lib.rs)
use streamer_client::{proactive_idr, rate_adapt, send_pacer};

use audio::{AudioSource, SoundThreads};
use common::ViewerId;
use common::secret::Secret;
use common::stop::StopSignals;
use desk::Access;
use encoder_slot::EncoderSlot;
use log_file::{Known, Log};
use mode::Mode;
use panel::{Pages, PanelSound, SharedPanel, run_panel};
use peer::Session;
use settings::Settings;
use signaling::ServerAddr;
use single_instance::{Instance, Refused};
use std::{collections::HashMap, env::args, io, process::ExitCode, sync::Arc};
use transmission::{Transmission, stop_before_exit};
use video::{CaptureClock, FrameSource, RateSetter};

/// Frames the source can be ahead of the slowest session before that session lags
/// (about 1 s at 30 fps). A lagging session drops frames and waits for the next keyframe.
const FRAME_CHANNEL_CAPACITY: usize = 30;

const USAGE: &str = "usage: streamer-client <https://host[:port] | local-ip:port> \
                     [--source file|vaapi-test|screen] [--mode game|balanced|watch] \
                     [--gop-seconds N] [--forget-screen] [--rate-control cqp|cbr|vbr] \
                     [--bitrate N[k|M]] [--pacer-factor F] [--allow-unsafe-kernel] \
                     [--audio [--audio-exclude PROGRAM]... [--audio-allow PROGRAM]... \
                     [--audio-allow-mic BROWSER]...]\n       \
                     streamer-client <address> --panel [--source screen|file]: the screen, or the \
                     test file, is sent when asked on the local panel\n       \
                     streamer-client: the same with the screen, in the browser, for the server in \
                     ~/.config/screensharing/server.conf, or the one it was compiled for\n\
                     the room secret is in SCREENSHARING_ROOM_SECRET_FILE, for a server that wants it";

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
#[derive(Debug, Clone, PartialEq)]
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
    /// Nothing starts by itself: the local panel commands (see `desk`), and asks for the rest
    panel: bool,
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
        panel: false,
    };
    let mut given_source = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--source" => {
                let source = match args.next().as_deref() {
                    Some("file") => SourceKind::File,
                    Some("vaapi-test") => SourceKind::VaapiTest,
                    Some("screen") => SourceKind::Screen,
                    other => return Err(format!("unknown source {other:?}\n{USAGE}")),
                };
                options.source = source;
                given_source = Some(source);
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
            "--panel" => options.panel = true,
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
    if options.panel {
        for (given, name) in [
            (options.mode.is_some(), "--mode"),
            (options.audio, "--audio"),
            (options.forget_screen, "--forget-screen"),
            (options.allow_unsafe_kernel, "--allow-unsafe-kernel"),
        ] {
            if given {
                return Err(format!("{name} does not go with --panel"));
            }
        }
        // The screen, unless the test file is asked for
        match given_source {
            None => options.source = SourceKind::Screen,
            Some(SourceKind::VaapiTest) => {
                return Err("--panel sends the screen, or the test file (--source file)".to_owned());
            }
            Some(_) => {}
        }
        if options.source == SourceKind::Screen && !cfg!(feature = "screen") {
            return Err(
                "this build has no screen capture: rebuild with --features screen, or use --panel \
                 with --source file"
                    .to_owned(),
            );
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

/// What starts the sound of `--audio`, on the clock of the video's frames.
type StartAudio =
    Arc<dyn Fn(CaptureClock) -> Result<(AudioSource, SoundThreads), String> + Send + Sync>;

/// Checks what `--audio` asks for before anything starts, the portal's dialog above all: an error
/// here is the command line's, or this build's. With it, what the panel switches.
#[cfg(feature = "audio")]
fn prepare_audio(options: &Options, panel_url: &str) -> Result<(StartAudio, PanelSound), String> {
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
            let panel_url = panel_url.to_owned();
            let start = move |clock| {
                println!("audio: capturing what the programs on this PC play, Discord never");
                captured_sound::start(&control, clock, panel_url.clone())
            };
            return Ok((Arc::new(start), sound));
        }
        #[cfg(not(feature = "screen"))]
        return Err("this build has no screen capture; rebuild with --features screen".to_owned());
    }
    drop((choices, panel_url));
    let start = |clock| {
        println!("audio: a test tone, 440 Hz on the left and 1000 Hz on the right");
        audio::start_test_tone(clock)
    };
    Ok((Arc::new(start), None))
}

#[cfg(not(feature = "audio"))]
fn prepare_audio(_options: &Options, _panel_url: &str) -> Result<(StartAudio, PanelSound), String> {
    Err("this build has no audio; rebuild with --features audio".to_owned())
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut log = None;
    let code = run(&mut log).await;
    // There was no panel to say why
    if by_icon() && log.is_none() && code != ExitCode::SUCCESS {
        let why = "Não foi possível abrir. Execute o programa em um terminal para ver o motivo.";
        aside("notify-send", &["--", app::name(), why]);
    }
    if let Some(log) = log {
        log.finish();
    }
    code
}

/// Without a single argument: opened by its icon, or as if it were. The panel commands, in the
/// browser, and what would be typed comes from [`settings`].
fn by_icon() -> bool {
    args().len() == 1
}

/// `--panel`, or the test video in its place if the settings ask for it. The address is theirs.
fn options_by_icon(settings: &Settings) -> Result<Options, String> {
    let test: &[&str] = if settings.test_video() {
        &["--source", "file"]
    } else {
        &[]
    };
    let given = ["", "", "--panel"].iter().chain(test);
    parse_args(given.map(|&argument| argument.to_owned()))
}

/// Opens the panel in the person's browser.
fn open_browser(url: &str) {
    aside("xdg-open", &[url]);
}

/// Runs one of the desktop's programs, without waiting for it: it can last as long as the browser.
fn aside(program: &'static str, arguments: &[&str]) {
    use std::{os::unix::process::CommandExt, process};
    let running = process::Command::new(program)
        .args(arguments)
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        // A Ctrl+C is for this program
        .process_group(0)
        .spawn();
    match running {
        Ok(mut child) => {
            std::thread::spawn(move || {
                if !child.wait().is_ok_and(|status| status.success()) {
                    eprintln!("{program} did not work");
                }
            });
        }
        Err(e) => eprintln!("{program} could not run: {e}"),
    }
}

/// How long a second click waits for the copy that is there to have a panel, or to end.
const OTHER_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

/// By the icon: this is the only copy, or `None` once the panel of the one there was opened.
async fn only_copy_or_its_panel() -> Result<Option<Instance>, Refused> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .map_err(|e| Refused::Unknown(e.to_string()))?;
    let since = std::time::Instant::now();
    loop {
        let refused = match single_instance::take() {
            Ok(instance) => return Ok(Some(instance)),
            Err(refused) => refused,
        };
        if let Refused::Running(Some(port)) = refused {
            let url = panel::Address::new(port).url();
            // One that is closing has nothing to show: its place is taken once it is gone
            if panel_goes_on(&client, &url).await {
                println!("the program is already open: its panel is at {url}");
                open_browser(&url);
                return Ok(None);
            }
        }
        if !matches!(refused, Refused::Running(_)) || since.elapsed() >= OTHER_LIMIT {
            return Err(refused);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn panel_goes_on(client: &reqwest::Client, url: &str) -> bool {
    let status = async {
        let response = client.get(format!("{url}/api/status")).send().await?;
        response.error_for_status()?.text().await
    };
    let status = status.await.ok();
    let status = status.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    status.is_some_and(|status| status["state"].as_str().is_some_and(|s| s != "closing"))
}

async fn run(log: &mut Option<Log>) -> ExitCode {
    // First: from here on SIGINT and SIGTERM stop the program in order, whatever its phase
    let mut stop = match StopSignals::install() {
        Ok(stop) => stop,
        Err(e) => {
            eprintln!("cannot handle SIGINT/SIGTERM: {e}");
            return ExitCode::FAILURE;
        }
    };
    let settings = match by_icon().then(Settings::from_env).transpose() {
        Ok(settings) => settings,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let options = match &settings {
        Some(settings) => options_by_icon(settings),
        None => parse_args(args()),
    };
    let options = match options {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let server = match settings {
        Some(_) => None,
        None => match ServerAddr::parse(&options.addr) {
            Ok(server) => Some(server),
            Err(msg) => {
                eprintln!("{msg}");
                return ExitCode::FAILURE;
            }
        },
    };
    // Before anything opens, the portal's dialog and the encoder above all
    let instance = match settings {
        Some(_) => only_copy_or_its_panel().await,
        None => single_instance::take().map(Some),
    };
    let mut instance = match instance {
        Ok(Some(instance)) => instance,
        Ok(None) => return ExitCode::SUCCESS,
        Err(refused) => {
            eprintln!("{}", why_not(&refused));
            return ExitCode::FAILURE;
        }
    };
    let known = Known::default();
    if settings.is_some() {
        let folder = single_instance::folder();
        let started = folder.ok_or_else(|| io::Error::other("no home folder"));
        match started.and_then(|folder| {
            println!("from here on in the log, in {}", folder.display());
            Log::start(&folder, known.clone())
        }) {
            Ok(started) => *log = Some(started),
            Err(e) => eprintln!("no log: {e}"),
        }
        println!("opened, version {}", signaling::VERSION);
    }
    let (listener, port) = match panel::listen().await {
        Ok(listening) => listening,
        Err(e) => {
            eprintln!("no port for the local panel: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = instance.set_panel(port) {
        eprintln!("another copy will not be told where this one's panel is: {e}");
    }
    instance.hold_until_exit();
    let panel_url = panel::Address::new(port).url();
    if port != panel::PORT {
        println!("another program has the local panel's usual address: it is at {panel_url}");
    }

    // On the panel it is chosen for each transmission
    let wanted = options.audio || options.panel && cfg!(feature = "audio");
    let audio = wanted.then(|| prepare_audio(&options, &panel_url));
    let (start_audio, sound) = match audio.transpose() {
        Ok(prepared) => prepared.unzip(),
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let Some(server) = server else {
        let Some(settings) = settings else {
            unreachable!("without settings the server was parsed");
        };
        let access = Access::Settings(settings.clone(), known);
        let (listening, sound) = ((listener, port), sound.flatten());
        return on_panel(
            options,
            listening,
            start_audio,
            sound,
            access,
            Some(settings),
            stop,
        )
        .await;
    };
    // Checked before the source starts, so a wrong one does not open the portal dialog. Never
    // printed.
    let room_secret = match common::secret::from_env_if_any() {
        Ok(secret) => {
            if secret.is_none() {
                println!("no room secret: only a server in the open mode makes a room without it");
            }
            secret
        }
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    if options.panel {
        let access = Access::Given(server, room_secret);
        let (listening, sound) = ((listener, port), sound.flatten());
        return on_panel(options, listening, start_audio, sound, access, None, stop).await;
    }
    let panel = panel::creating();
    tokio::spawn(run_panel(
        listener,
        port,
        Arc::clone(&panel),
        sound.flatten(),
        None,
        Pages::new(),
    ));
    let mut transmission = Transmission::new(EncoderSlot::new());
    let code = tokio::select! {
        code = transmit(&mut transmission, &options, start_audio, &server, room_secret.as_ref(), &panel, &panel_url) => code,
        name = stop.recv() => {
            // Without a source: the mode's menu and the portal's dialog may wait for the user
            // indefinitely
            if transmission.has_source() {
                println!("stopping ({name})");
            } else {
                println!("stopping ({name}) before the source started");
            }
            ExitCode::SUCCESS
        }
    };
    // Every way out (a signal, the server closing, an error) stops the capture and closes the
    // portal session, so the compositor stops sharing
    if let Err(problem) = stop_before_exit(transmission, again(stop.recv())).await {
        eprintln!("{problem}");
    }
    code
}

/// What `stop_before_exit` says of a second signal.
async fn again(signal: impl Future<Output = &'static str>) -> String {
    format!("{} again", signal.await)
}

/// How long everything may take to end once the program was closed on the panel: more than the
/// parts' own limits. Nobody may be looking at the terminal to press Ctrl+C again.
const CLOSE_LIMIT: std::time::Duration = std::time::Duration::from_secs(9);

/// `--panel`: waits for what is asked there, until the program is closed. With `settings` it was
/// opened by its icon.
async fn on_panel(
    options: Options,
    (listener, port): (tokio::net::TcpListener, u16),
    start_audio: Option<StartAudio>,
    sound: PanelSound,
    access: Access,
    settings: Option<Settings>,
    mut stop: StopSignals,
) -> ExitCode {
    let panel_url = panel::Address::new(port).url();
    let panel = panel::at_desk(start_audio.is_some(), options.source != SourceKind::Screen);
    let (mut desk, remote) = desk::Desk::new(
        options,
        start_audio,
        access,
        Arc::clone(&panel),
        panel_url.clone(),
    );
    let pages = Pages::new();
    let by_icon = settings.is_some();
    if let Some(settings) = settings {
        if let (Some(last), Some(desk)) = (settings.last_choice(), &mut panel.lock().unwrap().desk)
        {
            desk.choice = desk::Choice {
                sound: last.sound && desk.has_sound,
                ..last
            };
        }
        desk.alone = Some(desk::Alone {
            pages: pages.clone(),
            limit: desk::USELESS,
            keep: Box::new(move |choice| {
                let settings = settings.clone();
                // It waits for the disk
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = settings.keep(choice) {
                        eprintln!("the choices were not kept for the next time: {e}");
                    }
                });
            }),
        });
    }
    tokio::spawn(run_panel(listener, port, panel, sound, Some(remote), pages));
    println!("ready: start transmitting on the local panel: {panel_url}");
    if by_icon {
        open_browser(&panel_url);
    }
    let (heard, mut signals) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move { while heard.send(stop.recv().await).await.is_ok() {} });
    let closed = desk.run(&mut signals).await;
    let second = async {
        let signal = async { signals.recv().await.unwrap_or("the signal") };
        match closed {
            desk::Closed::Signal => again(signal).await,
            desk::Closed::Panel | desk::Closed::Itself => tokio::select! {
                why = again(signal) => why,
                () = tokio::time::sleep(CLOSE_LIMIT) => "it takes too long".to_owned(),
            },
        }
    };
    if let Err(problem) = stop_before_exit(desk.into_transmission(), second).await {
        eprintln!("{problem}");
    }
    ExitCode::SUCCESS
}

/// What the person who opened a second copy is told.
fn why_not(refused: &Refused) -> String {
    match refused {
        Refused::Running(Some(port)) => format!(
            "the program is already open on this PC: its panel is at {}. Only one runs at a time",
            panel::Address::new(*port).url()
        ),
        Refused::Running(None) => {
            "the program is already open on this PC. Only one runs at a time".to_owned()
        }
        Refused::Unknown(why) => {
            format!("cannot tell whether the program is already open on this PC: {why}")
        }
    }
}

/// The one transmission of the command line, from its source to its end.
async fn transmit(
    transmission: &mut Transmission,
    options: &Options,
    start_audio: Option<StartAudio>,
    server: &ServerAddr,
    room_secret: Option<&Secret>,
    panel: &SharedPanel,
    panel_url: &str,
) -> ExitCode {
    // Started first so a source that cannot run (a VA-API error, the wrong kernel, a cancelled
    // portal dialog) stops the program before a room is created
    if let Err(msg) = transmission.start(options, start_audio, panel).await {
        eprintln!("{msg}");
        return ExitCode::FAILURE;
    }
    let served = transmission.serve(server, room_secret, panel, panel_url);
    match served.await {
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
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
            panel: false,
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
    fn test_the_panel_sends_the_screen_and_asks_for_the_rest() {
        let with = |more: &[&str]| parse(&[&["127.0.0.1:3000", "--panel"], more].concat());
        let screen = with(&[]).map(|options| (options.source, options.panel));
        if cfg!(feature = "screen") {
            assert_eq!(screen, Ok((SourceKind::Screen, true)));
            assert!(with(&["--bitrate", "4M"]).is_ok());
        } else {
            assert!(screen.unwrap_err().contains("--features screen"));
        }
        assert_eq!(
            with(&["--source", "file"]).unwrap().source,
            SourceKind::File
        );
        for refused in [
            &["--mode", "game"][..],
            &["--audio"],
            &["--forget-screen"],
            &["--allow-unsafe-kernel"],
            &["--source", "vaapi-test"],
        ] {
            assert!(with(refused).is_err(), "{refused:?}");
        }
        // And the terminal's way is as it was
        assert!(!parse(&["127.0.0.1:3000"]).unwrap().panel);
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
            let refused = prepare_audio(&options, "").err().expect("refused");
            assert!(refused.contains("never captured"), "{refused}");
        }
    }

    #[cfg(not(feature = "audio"))]
    #[test]
    fn test_audio_needs_the_feature() {
        let refused = prepare_audio(&options(SourceKind::File), "").err();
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
        let err = Transmission::new(EncoderSlot::new())
            .start(&options(SourceKind::VaapiTest), None, &panel::creating())
            .await
            .err();
        assert!(err.is_some_and(|e| e.detail.contains("--features vaapi")));
    }

    #[cfg(not(feature = "screen"))]
    #[tokio::test]
    async fn test_screen_source_needs_the_feature() {
        let err = Transmission::new(EncoderSlot::new())
            .start(&options(SourceKind::Screen), None, &panel::creating())
            .await
            .err();
        assert!(err.is_some_and(|e| e.detail.contains("--features screen")));
    }
}
