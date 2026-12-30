//! Lists the programs playing, which would be captured and why the others would not, and records
//! a few seconds of the captured ones to a WAV file.
//!
//!     audio-probe --list [--seconds N]
//!     audio-probe --out FILE [--seconds N]
//!     both: [--audio-exclude PROGRAM]... [--audio-allow PROGRAM]... [--audio-allow-mic PROGRAM]...
//!           [--switch SECONDS on|off|call-on|call-off NAME]...
//!
//! --switch does what the panel does, that long after the start: to every program whose name, as
//! listed, has NAME in it (`all`: every one there is).
//!
//! The file is new, readable by its owner only, outside any git repository, and written at the
//! end: Ctrl+C leaves nothing behind. Titles of what plays are never read.

use audio_capture::{
    capture::{Event, Options, run},
    choices::{Change, Choices, Shared},
    graph::Program,
    hold::{Block, CHANNELS, RATE},
};
use std::{
    collections::BTreeSet,
    fs::OpenOptions,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const DEFAULT_SECONDS: u64 = 10;
const MAX_SECONDS: u64 = 60;

struct Args {
    out: Option<PathBuf>,
    seconds: u64,
    choices: Choices,
    switches: Vec<Switch>,
}

struct Switch {
    at: Duration,
    change: Change,
    name: String,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let (mut out, mut list, mut seconds) = (None, false, DEFAULT_SECONDS);
    let (mut exclude, mut allow, mut in_call) = (Vec::new(), Vec::new(), Vec::new());
    let mut switches = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--list" => list = true,
            "--out" => out = Some(PathBuf::from(value()?)),
            "--seconds" => {
                seconds = value()?
                    .parse()
                    .ok()
                    .filter(|seconds| (1..=MAX_SECONDS).contains(seconds))
                    .ok_or(format!("--seconds goes from 1 to {MAX_SECONDS}"))?;
            }
            "--audio-exclude" => exclude.push(value()?),
            "--audio-allow" => allow.push(value()?),
            "--audio-allow-mic" => in_call.push(value()?),
            "--switch" => switches.push(Switch {
                at: value()?
                    .parse()
                    .ok()
                    .and_then(|at| Duration::try_from_secs_f64(at).ok())
                    .ok_or("--switch needs seconds first")?,
                change: match value()?.as_str() {
                    "on" => Change::Sound(true),
                    "off" => Change::Sound(false),
                    "call-on" => Change::InCall(true),
                    "call-off" => Change::InCall(false),
                    other => return Err(format!("--switch cannot {other:?}")),
                },
                name: value()?,
            }),
            _ => return Err(format!("unknown argument {arg:?}")),
        }
    }
    if list == out.is_some() {
        return Err("give either --list or --out FILE".to_owned());
    }
    Ok(Args {
        out,
        seconds,
        choices: Choices::new(&exclude, &allow, &in_call)?,
        switches,
    })
}

/// Refuses a file that exists, or inside a git repository.
fn check_out(path: &Path) -> Result<(), String> {
    if path.symlink_metadata().is_ok() {
        return Err(format!("{} already exists", path.display()));
    }
    let folder = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let folder = folder
        .canonicalize()
        .map_err(|e| format!("{}: {e}", folder.display()))?;
    if folder.ancestors().any(|dir| dir.join(".git").exists()) {
        return Err("the recording must go outside any git repository".to_owned());
    }
    Ok(())
}

/// The recording: each block at its own time from the start, silence between them.
#[derive(Default)]
struct Recording {
    start: Option<Duration>,
    samples: Vec<f32>,
}

impl Recording {
    /// Blocks closer than this to the last one's end are contiguous: the clock's jitter.
    const JITTER_FRAMES: usize = RATE as usize / 100;

    fn add(&mut self, block: &Block, limit: Duration) {
        let start = *self.start.get_or_insert(block.at);
        let offset = block.at.saturating_sub(start);
        if offset >= limit {
            return;
        }
        let frame = (offset.as_secs_f64() * f64::from(RATE)).round() as usize;
        if frame > self.samples.len() / CHANNELS + Self::JITTER_FRAMES {
            self.samples.resize(frame * CHANNELS, 0.0);
        }
        self.samples.extend_from_slice(&block.samples);
    }

    fn peak(&self) -> f32 {
        self.samples.iter().fold(0.0, |peak, s| peak.max(s.abs()))
    }

    /// 16-bit WAV.
    fn wav(&self) -> Vec<u8> {
        let size = (self.samples.len() * 2) as u32;
        let frame = (CHANNELS * 2) as u16;
        let mut wav = Vec::with_capacity(44 + size as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + size).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&(CHANNELS as u16).to_le_bytes());
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * u32::from(frame)).to_le_bytes());
        wav.extend_from_slice(&frame.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&size.to_le_bytes());
        for sample in &self.samples {
            let sample = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        wav
    }
}

fn print_programs(at: Duration, programs: &BTreeSet<Program>) {
    println!(
        "[{:5.1} s] programs playing: {}",
        at.as_secs_f64(),
        programs.len()
    );
    for program in programs {
        let microphone = if program.microphone {
            ", microphone"
        } else {
            ""
        };
        match &program.excluded {
            None => println!("    captured  {}{microphone}", program.name),
            Some(reason) => println!("    excluded  {} ({reason})", program.name),
        }
    }
}

fn main() -> ExitCode {
    match probe() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("audio-probe: {e}");
            ExitCode::FAILURE
        }
    }
}

fn probe() -> Result<(), String> {
    let args = parse_args(std::env::args().skip(1))?;
    if let Some(out) = &args.out {
        check_out(out)?;
        println!("recording for {} s", args.seconds);
    }
    let limit = Duration::from_secs(args.seconds);
    let choices = Shared::new(args.choices);
    let mut switches = args.switches;
    switches.sort_by_key(|switch| switch.at);
    let mut switches = switches.into_iter().peekable();
    let mut playing = BTreeSet::new();
    let options = Options {
        choices: choices.clone(),
        list_only: args.out.is_none(),
    };
    let (sender, events) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let capture = std::thread::spawn(move || {
        run(&options, &stopped, move |event| {
            let _ = sender.send(event);
        });
    });

    let started = Instant::now();
    let mut recording = Recording::default();
    while let Some(left) = limit.checked_sub(started.elapsed()) {
        let next = switches
            .peek()
            .map(|switch| switch.at.saturating_sub(started.elapsed()));
        if next == Some(Duration::ZERO)
            && let Some(switch) = switches.next()
        {
            let programs: &BTreeSet<Program> = &playing;
            for program in programs {
                if switch.name == "all" || program.name.contains(&switch.name) {
                    choices.set(&program.id, switch.change);
                    println!(
                        "[{:5.1} s] {:?}: {}",
                        started.elapsed().as_secs_f64(),
                        switch.change,
                        program.name
                    );
                }
            }
            continue;
        }
        match events.recv_timeout(next.map_or(left, |next| left.min(next))) {
            Ok(Event::Connected) => println!(
                "[{:5.1} s] connected to PipeWire",
                started.elapsed().as_secs_f64()
            ),
            Ok(Event::Disconnected(reason)) => println!(
                "[{:5.1} s] capture stopped ({reason}): trying again",
                started.elapsed().as_secs_f64()
            ),
            Ok(Event::Programs(programs)) => {
                print_programs(started.elapsed(), &programs);
                playing = programs;
            }
            Ok(Event::Block(block)) => recording.add(&block, limit),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    stop.store(true, Ordering::Relaxed);
    capture.join().map_err(|_| "the capture thread panicked")?;

    let Some(out) = args.out else { return Ok(()) };
    if recording.samples.is_empty() {
        println!("no captured program played: nothing written");
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&out)
        .map_err(|e| format!("{}: {e}", out.display()))?;
    file.write_all(&recording.wav())
        .map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "written {}: {:.1} s, peak {:.2}",
        out.display(),
        (recording.samples.len() / CHANNELS) as f64 / f64::from(RATE),
        recording.peak()
    );
    Ok(())
}
