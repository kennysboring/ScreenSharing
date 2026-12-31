//! Capture probe: portal + PipeWire DMA-BUF + import + VPP into the last-frame surface,
//! printing fps, VPP time and surface cache hits/misses every second.
//!
//! cargo run --release -p screen-capture --features capture --example capture-probe -- \
//!     [--seconds N] [--dump-frame /path/outside/git/frame.png] [--forget-screen] \
//!     [--encode /path/outside/git/out.h264 [--viewer FROM-TO] [--join-lead MS]
//!      [--rate-control cqp|cbr|vbr] [--bitrate BPS] [--max-qp QP]
//!      [--rate-steps BPS[/QP][,BPS[/QP]...] [--step-seconds N]]]
//!
//! Every mode but `--verify-h264` opens the portal and uses the GPU (the VPP; `--encode` and
//! `--idle-sweep` also the VCE): it refuses on a kernel that is not accepted or without
//! `SCREENSHARING_GPU_RUN=1`, which only the scripts written for GPU runs set (see
//! `vaapi_encoder::kernel::gpu_run_allowed`). `--check-args` reads the arguments, checks the
//! output paths as the run would (each directory exists, no file exists yet, none inside a git
//! work tree), says what the run would do, and exits before the portal or the GPU.
//!
//! `--encode` (3c) submits frames to the VCE: accepted kernels only, with your work saved. It
//! simulates one viewer between FROM and TO seconds (default 3-20): idle before and after, an
//! IDR when it joins, a 30 fps cap and 1 s keepalives while it watches. MS milliseconds before
//! it subscribes (default 500, 0 for none), the viewer "joins": the encoder is warmed up, as
//! the streamer does when a viewer joins and its connection is being set up. `--rate-control`
//! picks the mode (default cqp); `--bitrate` is the CBR rate or the VBR peak (default 4000000).
//! `--rate-steps` (CBR or VBR) sets each rate in turn while the viewer watches, N seconds apart
//! (default 5) from its subscription, as the streamer's rate controller does: the next frame
//! carries it, without an IDR (rates as `4000000`, `4000k` or `4M`). `--max-qp` (CBR or VBR)
//! opens the encoder with that QP ceiling instead of 42, and `/QP` after a step's rate sets
//! one with the step (a step without it goes back to 42); 26 to 51. Mesa hands the firmware a
//! new config only when the target changes, the QP ceiling with it: a step that keeps the rate
//! and changes only the ceiling is reported as staying in Mesa (`--sequence qp` of
//! ~/screensharing-netem/probe-rate-steps.sh measures whether the firmware follows).
//! The diagnostics build ends with the frame sizes, the rates and a VBV check; then, for the
//! start (the viewer's IDR until the first step) and for each rate step: kbit/s, frames and
//! average QP in each whole second, its QP average and highest and P-frame sizes, what the misc
//! buffers carry (peak, Mesa's target, QP range, VBV) and whether Mesa hands them to the
//! firmware (only when the target changes, see
//! `vaapi_encoder::rate::reaches_firmware`); for each step also when it showed in the rate
//! (against the stream's own rate in the second before it when going up, see
//! `screen_capture::frame_stats::RateEffect`) and in the P frames' QP (`QpEffect`: the first
//! one 2 or more from the second before, and whether an IDR came in between), the largest
//! 0.5 s in its first second against the new VBV, and the IDRs off the GOP grid (a step must
//! cause none). It also says where Mesa's rate control GOP restarts (960 pictures with
//! this GOP; `vaapi_encoder::rate::mesa_rc_gop_frames`), to compare with the rates.
//!
//! Diagnostics build (`--features capture,diagnostics`):
//! - `--count-identical N`: N seconds reading every frame back after the VPP, counting frames
//!   identical to the previous one;
//! - `--show-damage /path/outside/git/damage.png`: prints the damage rectangles of a few frames,
//!   counts the distinct ones, and writes one frame with them outlined;
//! - `--check-pattern GEN.csv`: reads the tearing pattern (spikes/tearing-pattern) from every
//!   captured DMA-BUF and reports torn, repeated and skipped frames and the latency against the
//!   generator's log;
//! - `--verify-h264 FILE.h264 [--pattern-log GEN.csv]`: no capture, no GPU. Decodes a file
//!   written by `--encode` with ffmpeg on the CPU and checks the same pattern in every frame
//!   (pts and publish times come from FILE.h264.pts.csv);
//! - `--frames-csv FILE.csv` (with `--check-pattern` or `--verify-h264`): one line per picture
//!   (N, pts, publish time, verdict, fence pending before the VPP) written to a new file;
//! - `--pts-gaps`: counts intervals between consecutive captured frames' pts, without reading
//!   the buffers (to compare runs with and without `--check-pattern`);
//! - `--idle-sweep`: no portal, no capture, nothing written. Encodes synthetic frames after
//!   pauses of 0.25 to 4 s (see `screen_capture::idle_sweep`) and reports each encode's time.
//!   Submits frames to the VCE: accepted kernels only, with your work saved.
//! - `--readback-bench [--bench-seconds N]`: what reading the converted picture back costs (the
//!   dedupe design). Phase 1, no portal: a synthetic NV12 surface, each read mode for N s at
//!   60 a second. Phase 2, the capture (no encode): 10 s without reads, then each mode for N s
//!   (default 10), with the frames, pts gaps and pending fences of each stretch. Modes: a
//!   1920x40 strip and the whole picture, by vaGetImage (see `screen_capture::readback_bench`).

use screen_capture::{
    dump, portal,
    shutdown::StopReason,
    thread::{self, CaptureOptions, EncodeOptions},
    token::TokenStore,
};
use std::{
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use vaapi_encoder::{Nal, bitstream::nal_type, kernel, rate::RateControl};

/// The screen source's frame rate cap. The GOP is the probe's own, 2 s (60 frames): the
/// streamer's screen source has used 4 s (`SCREEN_GOP_SECONDS`) since both were written on
/// 2026-11-06, so the probe gets an IDR every 2 s where the streamer gets one every 4 s.
const MAX_FPS: u32 = 30;
const GOP_FRAMES: u32 = 2 * MAX_FPS;
const MIN_FORCED_IDR_INTERVAL: Duration = Duration::from_secs(1);

struct Args {
    seconds: u64,
    dump_frame: Option<PathBuf>,
    forget_screen: bool,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    count_identical: bool,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    show_damage: Option<PathBuf>,
    encode: Option<PathBuf>,
    viewer: (Duration, Duration),
    join_lead: Duration,
    rate_control: RateControl,
    /// The QP ceiling the encoder opens with, if not the usual one
    max_qp: Option<u32>,
    /// Rates set one after the other while the viewer watches, `step_every` apart, and the QP
    /// ceiling each sets with it (`None`: the usual one)
    rate_steps: Vec<u32>,
    step_max_qp: Vec<Option<u32>>,
    step_every: Duration,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    check_pattern: Option<PathBuf>,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    verify_h264: Option<PathBuf>,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pattern_log: Option<PathBuf>,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    frames_csv: Option<PathBuf>,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pts_gaps: bool,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    idle_sweep: bool,
    /// The readback bench, each read mode for this long (diagnostics)
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    readback_bench: Option<Duration>,
    /// Only read the arguments
    check_args: bool,
}

fn positive(value: Option<String>, what: &str) -> Result<u64, String> {
    value
        .and_then(|s| s.parse().ok())
        .filter(|&s| s > 0)
        .ok_or_else(|| format!("{what} needs a positive number of seconds"))
}

fn diagnostics_only(flag: &str) -> Result<(), String> {
    if cfg!(feature = "diagnostics") {
        Ok(())
    } else {
        Err(format!(
            "{flag} needs the diagnostics build (--features capture,diagnostics)"
        ))
    }
}

fn parse_args(command_line: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        seconds: 30,
        dump_frame: None,
        forget_screen: false,
        count_identical: false,
        show_damage: None,
        encode: None,
        viewer: (Duration::from_secs(3), Duration::from_secs(20)),
        join_lead: Duration::from_millis(500),
        rate_control: RateControl::Cqp,
        max_qp: None,
        rate_steps: Vec::new(),
        step_max_qp: Vec::new(),
        step_every: Duration::from_secs(5),
        check_pattern: None,
        verify_h264: None,
        pattern_log: None,
        frames_csv: None,
        pts_gaps: false,
        idle_sweep: false,
        readback_bench: None,
        check_args: false,
    };
    let mut mode: Option<String> = None;
    let mut bitrate: u32 = 4_000_000;
    let mut it = command_line.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--seconds" => args.seconds = positive(it.next(), "--seconds")?,
            "--check-args" => args.check_args = true,
            "--dump-frame" => {
                args.dump_frame = Some(it.next().ok_or("--dump-frame needs a file path")?.into());
            }
            "--forget-screen" => args.forget_screen = true,
            "--count-identical" => {
                diagnostics_only("--count-identical")?;
                args.count_identical = true;
                args.seconds = positive(it.next(), "--count-identical")?;
            }
            "--show-damage" => {
                diagnostics_only("--show-damage")?;
                args.show_damage = Some(
                    it.next()
                        .ok_or("--show-damage needs a PNG file path")?
                        .into(),
                );
            }
            "--check-pattern" => {
                diagnostics_only("--check-pattern")?;
                args.check_pattern = Some(
                    it.next()
                        .ok_or("--check-pattern needs the generator's CSV log")?
                        .into(),
                );
            }
            "--verify-h264" => {
                diagnostics_only("--verify-h264")?;
                args.verify_h264 = Some(it.next().ok_or("--verify-h264 needs a file")?.into());
            }
            "--pts-gaps" => {
                diagnostics_only("--pts-gaps")?;
                args.pts_gaps = true;
            }
            "--frames-csv" => {
                diagnostics_only("--frames-csv")?;
                args.frames_csv = Some(it.next().ok_or("--frames-csv needs a file path")?.into());
            }
            "--pattern-log" => {
                args.pattern_log = Some(
                    it.next()
                        .ok_or("--pattern-log needs the generator's CSV log")?
                        .into(),
                );
            }
            "--idle-sweep" => {
                diagnostics_only("--idle-sweep")?;
                args.idle_sweep = true;
            }
            "--readback-bench" => {
                diagnostics_only("--readback-bench")?;
                args.readback_bench.get_or_insert(Duration::from_secs(10));
            }
            "--bench-seconds" => {
                diagnostics_only("--bench-seconds")?;
                args.readback_bench =
                    Some(Duration::from_secs(positive(it.next(), "--bench-seconds")?));
            }
            "--encode" => {
                args.encode = Some(it.next().ok_or("--encode needs a file path")?.into());
            }
            "--rate-control" => mode = Some(it.next().ok_or("--rate-control needs a mode")?),
            "--bitrate" => {
                bitrate = it
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or("--bitrate needs bits per second")?;
            }
            "--rate-steps" => {
                let list = it.next().ok_or("--rate-steps needs rates")?;
                let steps = list
                    .split(',')
                    .map(parse_step)
                    .collect::<Result<Vec<_>, _>>()?;
                (args.rate_steps, args.step_max_qp) = steps.into_iter().unzip();
            }
            "--max-qp" => {
                args.max_qp = Some(parse_max_qp(&it.next().ok_or("--max-qp needs a QP")?)?);
            }
            "--step-seconds" => {
                args.step_every = Duration::from_secs(positive(it.next(), "--step-seconds")?);
            }
            "--join-lead" => {
                args.join_lead = it
                    .next()
                    .and_then(|s| s.parse().ok())
                    .map(Duration::from_millis)
                    .ok_or("--join-lead needs milliseconds")?;
            }
            "--viewer" => {
                let range = it.next().ok_or("--viewer needs FROM-TO seconds")?;
                let (from, to) = range
                    .split_once('-')
                    .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)))
                    .filter(|(a, b)| a < b)
                    .ok_or("--viewer needs FROM-TO seconds with FROM < TO")?;
                args.viewer = (Duration::from_secs(from), Duration::from_secs(to));
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    args.rate_control = match mode.as_deref() {
        None | Some("cqp") => RateControl::Cqp,
        Some("cbr") => RateControl::Cbr {
            bits_per_second: bitrate,
        },
        Some("vbr") => RateControl::Vbr {
            peak_bits_per_second: bitrate,
        },
        Some(other) => return Err(format!("--rate-control {other}: use cqp, cbr or vbr")),
    };
    args.rate_control.validate().map_err(|e| e.to_string())?;
    #[cfg(feature = "diagnostics")]
    if let Some(per_mode) = args.readback_bench {
        if args.encode.is_some() {
            return Err(
                "--readback-bench measures the capture alone: not with --encode".to_owned(),
            );
        }
        // Phase 2 lasts its schedule, and a little more for the last stretch to close
        args.seconds = (screen_capture::readback_bench::Schedule::new(per_mode).total()
            + Duration::from_secs(2))
        .as_secs();
    }
    if args.max_qp.is_some() {
        if args.encode.is_none() {
            return Err("--max-qp needs --encode".to_owned());
        }
        if args.rate_control.params(MAX_FPS).is_none() {
            return Err("--max-qp needs --rate-control cbr or vbr".to_owned());
        }
    }
    if !args.rate_steps.is_empty() {
        if args.encode.is_none() {
            return Err("--rate-steps needs --encode".to_owned());
        }
        for &bps in &args.rate_steps {
            let step = args
                .rate_control
                .with_peak(bps)
                .ok_or("--rate-steps needs --rate-control cbr or vbr")?;
            step.validate().map_err(|e| e.to_string())?;
        }
        let (from, to) = args.viewer;
        let last = from + args.step_every * args.rate_steps.len() as u32;
        if last >= to {
            return Err(format!(
                "--rate-steps: the last step comes {} s after the start, after the viewer \
                 leaves at {} s (widen --viewer)",
                last.as_secs(),
                to.as_secs()
            ));
        }
    }
    Ok(args)
}

/// A rate step: `BPS` or `BPS/QP` (with a QP ceiling).
fn parse_step(text: &str) -> Result<(u32, Option<u32>), String> {
    match text.split_once('/') {
        None => Ok((parse_rate(text)?, None)),
        Some((rate, qp)) => Ok((parse_rate(rate)?, Some(parse_max_qp(qp)?))),
    }
}

/// A QP ceiling, within what `vaapi_encoder::rate::validate_max_qp` accepts.
fn parse_max_qp(text: &str) -> Result<u32, String> {
    let qp = text
        .parse::<u32>()
        .map_err(|_| format!("{text:?}: a QP ceiling is a number, 26 to 51"))?;
    vaapi_encoder::rate::validate_max_qp(qp).map_err(|e| e.to_string())?;
    Ok(qp)
}

/// `4000000`, `4000k` or `4M` bits per second.
fn parse_rate(text: &str) -> Result<u32, String> {
    let (digits, unit) = match text.as_bytes().last() {
        Some(b'k' | b'K') => (&text[..text.len() - 1], 1_000),
        Some(b'M' | b'm') => (&text[..text.len() - 1], 1_000_000),
        _ => (text, 1),
    };
    digits
        .parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(|| format!("{text:?}: use bits per second, like 4000000, 4000k or 4M"))
}

/// What the probe's encode sink saw.
struct Output {
    file: BufWriter<File>,
    /// `frame,pts_ns,publish_ns` per encoded frame, for --verify-h264
    times: BufWriter<File>,
    frames: u64,
    idrs: u64,
    bytes: u64,
    first_pts: Option<Duration>,
    last_pts: Option<Duration>,
    /// Frames whose pts was not strictly after the previous frame's
    pts_violations: u64,
    write_error: Option<String>,
    /// (pts, IDR, bytes, QP of its first slice) per picture
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pictures: Vec<(Duration, bool, usize, Option<u8>)>,
    /// The picture being received: IDR, bytes so far, QP of its first slice
    picture: (bool, usize, Option<u8>),
}

impl Output {
    fn take(&mut self, nal: &Nal, pts: Duration) {
        if nal_type(&nal.data) == Some(5) {
            self.idrs += 1;
            self.picture.0 = true;
        }
        if self.picture.2.is_none() && matches!(nal_type(&nal.data), Some(1 | 5)) {
            self.picture.2 = vaapi_encoder::bitstream::slice_qp(
                &nal.data,
                vaapi_encoder::bitstream::PIC_INIT_QP,
            );
        }
        self.picture.1 += nal.data.len();
        if nal.last_in_frame {
            let (idr, bytes, qp) = std::mem::take(&mut self.picture);
            self.pictures.push((pts, idr, bytes, qp));
            let line = format!("{},{},{}\n", self.frames, pts.as_nanos(), monotonic_ns());
            if let Err(e) = self.times.write_all(line.as_bytes()) {
                self.write_error.get_or_insert(e.to_string());
            }
            self.frames += 1;
            if self.last_pts.is_some_and(|last| pts <= last) {
                self.pts_violations += 1;
            }
            self.first_pts.get_or_insert(pts);
            self.last_pts = Some(pts);
        }
        self.bytes += nal.data.len() as u64;
        let written = self
            .file
            .write_all(&[0, 0, 0, 1])
            .and_then(|()| self.file.write_all(&nal.data));
        if let Err(e) = written {
            self.write_error.get_or_insert(e.to_string());
        }
    }
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write into
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec.max(0) as u64 * 1_000_000_000 + ts.tv_nsec.max(0) as u64
}

fn times_path(h264: &std::path::Path) -> PathBuf {
    let mut name = h264.as_os_str().to_owned();
    name.push(".pts.csv");
    PathBuf::from(name)
}

/// `--verify-h264`: decodes the file with ffmpeg on the CPU (never the GPU) and checks the
/// tearing pattern in every frame.
#[cfg(feature = "diagnostics")]
fn verify_h264(
    file: &std::path::Path,
    log: Option<&std::path::Path>,
    frames_csv: Option<&std::path::Path>,
) -> Result<(), String> {
    use screen_capture::pattern_check::{PatternChecker, load_commit_log};
    use std::{
        io::Read,
        process::{Command, Stdio},
    };

    let times: Vec<(Option<u64>, Option<u64>)> = std::fs::read_to_string(times_path(file))
        .map(|text| {
            text.lines()
                .skip(1)
                .map(|line| {
                    let mut fields = line.split(',').skip(1).map(|f| f.trim().parse().ok());
                    (fields.next().flatten(), fields.next().flatten())
                })
                .collect()
        })
        .unwrap_or_else(|e| {
            eprintln!(
                "verify: no {} ({e}): no latency",
                times_path(file).display()
            );
            Vec::new()
        });
    let probe = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["stream=width,height", "-of", "csv=p=0"])
        .arg(file)
        .output()
        .map_err(|e| format!("ffprobe: {e}"))?;
    let size = String::from_utf8_lossy(&probe.stdout);
    let (w, h) = size
        .trim()
        .split_once(',')
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        .ok_or_else(|| format!("ffprobe gave no size for {}", file.display()))?;
    let mut ffmpeg = Command::new("ffmpeg")
        .args(["-v", "error", "-hwaccel", "none", "-i"])
        .arg(file)
        .args(["-f", "rawvideo", "-pix_fmt", "gray", "-"])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    let mut out = ffmpeg.stdout.take().ok_or("ffmpeg has no stdout")?;
    let mut frame = vec![0u8; (w * h) as usize];
    let mut checker = PatternChecker::new();
    let mut index = 0usize;
    while out.read_exact(&mut frame).is_ok() {
        let luma = |x: u32, y: u32| (x < w && y < h).then(|| frame[(y * w + x) as usize]);
        if checker.needs_locate() {
            checker.locate(&luma, w, h);
        }
        let (pts, publish) = times.get(index).copied().unwrap_or((None, None));
        checker.check(&luma, pts, publish, None);
        index += 1;
    }
    let status = ffmpeg.wait().map_err(|e| format!("ffmpeg: {e}"))?;
    if !status.success() {
        eprintln!("verify: ffmpeg exited with {status}");
    }
    eprintln!("verify: {index} decoded frames of {w}x{h}");
    let commits = match log.map(load_commit_log) {
        Some(Ok(commits)) => Some(commits),
        Some(Err(e)) => return Err(format!("pattern log: {e}")),
        None => None,
    };
    for line in checker.report(commits.as_ref()) {
        eprintln!("verify: {line}");
    }
    if let Some(path) = frames_csv {
        checker
            .write_records(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        eprintln!("verify: frames written to {}", path.display());
    }
    Ok(())
}

/// What the run would do, for `--check-args`.
fn describe_run(args: &Args) -> String {
    #[cfg(feature = "diagnostics")]
    if args.verify_h264.is_some() {
        return "verify an .h264 file on the CPU (no portal, no GPU)".to_owned();
    }
    #[cfg(feature = "diagnostics")]
    if args.idle_sweep {
        return "idle sweep: encode synthetic frames on the VCE (no portal)".to_owned();
    }
    #[cfg(feature = "diagnostics")]
    if let Some(per_mode) = args.readback_bench {
        return format!(
            "readback bench: phase 1 on a synthetic surface (no portal), then phase 2 capturing \
             for {} s (10 s without reads, then {} s per read mode; VPP on the GPU, no encode)",
            args.seconds,
            per_mode.as_secs()
        );
    }
    let mut what = format!(
        "capture the screen for {} s through the portal (VPP on the GPU)",
        args.seconds
    );
    if args.encode.is_some() {
        let (from, to) = args.viewer;
        what += &format!(
            ", encode on the VCE ({:?}{}) for a viewer from {} to {} s",
            args.rate_control,
            args.max_qp
                .map_or(String::new(), |qp| format!(", QP ceiling {qp}")),
            from.as_secs(),
            to.as_secs()
        );
        if !args.rate_steps.is_empty() {
            let steps: Vec<String> = args
                .rate_steps
                .iter()
                .zip(&args.step_max_qp)
                .map(|(b, qp)| match qp {
                    Some(qp) => format!("{}k/QP {qp}", b / 1000),
                    None => format!("{}k", b / 1000),
                })
                .collect();
            what += &format!(
                ", rate steps {} every {} s",
                steps.join(", "),
                args.step_every.as_secs()
            );
        }
    }
    what
}

/// The files the run would write (`--dump-frame`, `--show-damage`, `--encode` and its
/// `.pts.csv`): each directory must exist, no file may exist yet, and none may be inside a git
/// work tree. `--check-args` runs it too, so a script finds out before the portal and the GPU.
fn check_output_paths(args: &Args) -> Result<(), String> {
    let times = args.encode.as_deref().map(times_path);
    for path in [&args.dump_frame, &args.show_damage, &args.encode, &times]
        .into_iter()
        .flatten()
    {
        dump::check_dump_path(path)?;
    }
    Ok(())
}

/// Whether the run needs the GPU (and so the gate): every mode but the CPU verification.
fn uses_gpu(args: &Args) -> bool {
    #[cfg(feature = "diagnostics")]
    if args.verify_h264.is_some() {
        return false;
    }
    let _ = args;
    true
}

async fn run() -> Result<(), String> {
    let args = parse_args(std::env::args().skip(1))?;
    if args.check_args {
        check_output_paths(&args)?;
        eprintln!(
            "capture-probe: arguments ok; the run would {}",
            describe_run(&args)
        );
        if uses_gpu(&args) {
            eprintln!(
                "capture-probe: it needs an accepted kernel ({}) and {}=1",
                kernel::accepted_list(),
                kernel::GPU_RUN_ENV
            );
        }
        return Ok(());
    }
    #[cfg(feature = "diagnostics")]
    if let Some(file) = &args.verify_h264 {
        return verify_h264(
            file,
            args.pattern_log.as_deref(),
            args.frames_csv.as_deref(),
        );
    }
    // Every mode from here on uses the GPU: an accepted kernel, and only from a script made for it
    let release = kernel::running_release().map_err(|e| format!("kernel release: {e}"))?;
    kernel::gpu_run_allowed(&release, std::env::var_os(kernel::GPU_RUN_ENV).as_deref())?;
    #[cfg(feature = "diagnostics")]
    if args.idle_sweep {
        return idle_sweep();
    }
    #[cfg(feature = "diagnostics")]
    if let Some(per_mode) = args.readback_bench {
        readback_bench_synthetic(per_mode)?;
    }
    check_output_paths(&args)?;
    let store = TokenStore::from_env().map_err(|e| format!("restore token: {e}"))?;
    if args.forget_screen {
        store
            .forget()
            .map_err(|e| format!("forgetting the screen choice: {e}"))?;
        eprintln!("forgot the stored screen choice");
    }

    let output = match &args.encode {
        Some(path) => {
            let create = |path: &std::path::Path| {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .map_err(|e| format!("{}: {e}", path.display()))
            };
            let file = create(path)?;
            let mut times = BufWriter::new(create(&times_path(path))?);
            times
                .write_all(b"frame,pts_ns,publish_ns\n")
                .map_err(|e| e.to_string())?;
            eprintln!(
                "probe: encoding to {} (frames go to the VCE); viewer from {} s to {} s, \
                 joining {} ms before",
                path.display(),
                args.viewer.0.as_secs(),
                args.viewer.1.as_secs(),
                args.join_lead.min(args.viewer.0).as_millis()
            );
            Some(Arc::new(Mutex::new(Output {
                file: BufWriter::new(file),
                times,
                frames: 0,
                idrs: 0,
                bytes: 0,
                first_pts: None,
                last_pts: None,
                pts_violations: 0,
                pictures: Vec::new(),
                picture: (false, 0, None),
                write_error: None,
            })))
        }
        None => None,
    };

    let mut portal = portal::open(Some(&store), std::future::pending::<()>())
        .await
        .map_err(|e| format!("portal: {e}"))?;
    eprintln!("portal: node {}, size {:?}", portal.node_id, portal.size);
    let fd = portal
        .fd
        .take()
        .ok_or("the portal session has no PipeWire fd")?;

    let start = Instant::now();
    let (from, to) = args.viewer;
    let encode = output.as_ref().map(|output| {
        let sink = Arc::clone(output);
        EncodeOptions {
            bounds: None,
            max_fps: MAX_FPS,
            gop_frames: GOP_FRAMES,
            min_forced_idr_interval: MIN_FORCED_IDR_INTERVAL,
            rate_control: args.rate_control,
            max_qp: args.max_qp,
            allow_unsafe_kernel: false,
            has_receivers: Box::new(move || (from..to).contains(&start.elapsed())),
            publish: Box::new(move |nal, pts| {
                // The lock is only held to record one NAL
                if let Ok(mut o) = sink.lock() {
                    o.take(&nal, pts);
                }
            }),
            // The probe has no sessions: no backpressure
            queue_wait: None,
            skipped_total: None,
        }
    });
    let (control, handle) = thread::spawn(
        portal.node_id,
        fd,
        CaptureOptions {
            stats_interval: Duration::from_secs(1),
            on_format: None,
            dump_frame: args.dump_frame,
            encode,
            #[cfg(feature = "diagnostics")]
            count_identical: args.count_identical,
            #[cfg(feature = "diagnostics")]
            show_damage: args.show_damage,
            #[cfg(feature = "diagnostics")]
            check_pattern: args.check_pattern,
            #[cfg(feature = "diagnostics")]
            pattern_frames: args.frames_csv,
            #[cfg(feature = "diagnostics")]
            count_pts_gaps: args.pts_gaps,
            #[cfg(feature = "diagnostics")]
            readback_bench: args
                .readback_bench
                .map(screen_capture::readback_bench::Schedule::new),
        },
    )
    .map_err(|e| format!("starting the capture thread: {e}"))?;

    // When each rate step was set, on the pts clock (CLOCK_MONOTONIC), and the rate
    let steps: Arc<Mutex<Vec<(Duration, u32)>>> = Arc::default();
    // The simulated viewer asks for a keyframe when it subscribes, as a session does
    if output.is_some() {
        let control = control.clone();
        let lead = args.join_lead.min(from);
        let (rate_steps, step_max_qp, step_every, rate_control) = (
            args.rate_steps.clone(),
            args.step_max_qp.clone(),
            args.step_every,
            args.rate_control,
        );
        let steps = Arc::clone(&steps);
        tokio::spawn(async move {
            if !lead.is_zero() {
                tokio::time::sleep_until((start + from - lead).into()).await;
                eprintln!(
                    "probe: viewer joining, {} ms before it subscribes: warm-up",
                    lead.as_millis()
                );
                control.warm_up();
            }
            tokio::time::sleep_until((start + from).into()).await;
            eprintln!("probe: viewer subscribes");
            control.request_keyframe(vaapi_encoder::schedule::IdrReason::Join);
            for (k, &bps) in rate_steps.iter().enumerate() {
                tokio::time::sleep_until((start + from + step_every * (k as u32 + 1)).into()).await;
                let Some(step) = rate_control.with_peak(bps) else {
                    break;
                };
                if let Ok(mut steps) = steps.lock() {
                    steps.push((Duration::from_nanos(monotonic_ns()), bps));
                }
                let max_qp = step_max_qp.get(k).copied().flatten();
                eprintln!(
                    "probe: rate step to {} kbit/s{}",
                    bps / 1000,
                    max_qp.map_or(String::new(), |qp| format!(", QP ceiling {qp}"))
                );
                control.set_rate_with_max_qp(step, max_qp);
            }
            tokio::time::sleep_until((start + to).into()).await;
            eprintln!("probe: viewer leaves");
        });
    }

    let mut done = tokio::task::spawn_blocking(move || handle.join());
    let deadline = tokio::time::sleep(Duration::from_secs(args.seconds));
    tokio::pin!(deadline);
    let joined = tokio::select! {
        joined = &mut done => joined,
        _ = &mut deadline => { control.stop(); done.await }
        _ = tokio::signal::ctrl_c() => { control.stop(); done.await }
        () = portal.closed() => { control.portal_closed(); done.await }
    };

    // When the user ended the share, the compositor already closed the session
    if !matches!(joined, Ok(Ok(Err(StopReason::SharingEnded))))
        && let Err(e) = portal.close().await
    {
        eprintln!("portal: closing the session: {e}");
    }
    if let Some(output) = output {
        let mut o = output
            .lock()
            .map_err(|_| "the encode sink lock is poisoned")?;
        if let Err(e) = o.file.flush().and_then(|()| o.times.flush()) {
            o.write_error.get_or_insert(e.to_string());
        }
        let span = match (o.first_pts, o.last_pts) {
            (Some(a), Some(b)) => format!("{:.3} s", (b - a).as_secs_f64()),
            _ => "-".to_owned(),
        };
        eprintln!(
            "probe: file has {} frames, {} IDR, {} bytes; pts span {span}; pts strictly \
             increasing: {}",
            o.frames,
            o.idrs,
            o.bytes,
            if o.pts_violations == 0 {
                "yes".to_owned()
            } else {
                format!("NO ({} violations)", o.pts_violations)
            }
        );
        if let Some(e) = &o.write_error {
            eprintln!("probe: writing the file failed: {e}");
        }
        #[cfg(feature = "diagnostics")]
        report_frame_sizes(
            &o.pictures,
            args.rate_control,
            &steps.lock().map(|s| s.clone()).unwrap_or_default(),
            (args.max_qp, &args.step_max_qp),
            // The viewer's warm-up encode, unless there is no lead
            u32::from(!args.join_lead.min(args.viewer.0).is_zero()),
        );
    }
    match joined {
        Ok(Ok(outcome)) => outcome.map_err(|reason| reason.to_string()),
        Ok(Err(_)) => Err("the capture thread panicked".to_owned()),
        Err(e) => Err(format!("waiting for the capture thread: {e}")),
    }
}

/// Frame sizes, rates and the VBV check of an `--encode` run.
#[cfg(feature = "diagnostics")]
fn report_frame_sizes(
    pictures: &[(Duration, bool, usize, Option<u8>)],
    rate_control: RateControl,
    steps: &[(Duration, u32)],
    // The QP ceiling at the start and each step's (`None`: the usual one)
    (start_qp, step_qps): (Option<u32>, &[Option<u32>]),
    warm_ups: u32,
) {
    use screen_capture::frame_stats::{self, Frame, Sizes};
    let frames: Vec<Frame> = pictures
        .iter()
        .map(|&(pts, idr, bytes, qp)| Frame {
            pts,
            idr,
            bytes,
            qp,
        })
        .collect();
    // QP of the pictures from `from` (pts) until `to`: average, highest, how many read
    let qp_of = |from: Duration, to: Option<Duration>| {
        let qps: Vec<u8> = pictures
            .iter()
            .filter(|p| p.0 >= from && to.is_none_or(|to| p.0 < to))
            .filter_map(|p| p.3)
            .collect();
        match qps.iter().max() {
            Some(max) => format!(
                "QP avg {:.1}, max {max} ({} frames read)",
                qps.iter().map(|&q| f64::from(q)).sum::<f64>() / qps.len() as f64,
                qps.len()
            ),
            None => "QP not read".to_owned(),
        }
    };
    eprintln!("probe: {}", qp_of(Duration::ZERO, None));
    let interval = Duration::from_secs(1) / MAX_FPS;
    eprintln!("probe: rate control {rate_control:?}");
    eprintln!(
        "probe: IDR sizes: {}",
        Sizes::of(frames.iter().filter(|f| f.idr).map(|f| f.bytes))
    );
    eprintln!(
        "probe: P sizes: {}",
        Sizes::of(frames.iter().filter(|f| !f.idr).map(|f| f.bytes))
    );
    eprintln!(
        "probe: average {:.0} kbit/s, peak in 1 s {:.0} kbit, peak in 0.5 s {:.0} kbit",
        frame_stats::average_bps(&frames, interval) / 1000.0,
        frame_stats::peak_bits(&frames, Duration::from_secs(1)) as f64 / 1000.0,
        frame_stats::peak_bits(&frames, Duration::from_millis(500)) as f64 / 1000.0
    );
    if let Some(p) = rate_control.params(MAX_FPS) {
        // The VBV asked for, and larger ones: which one the encoder really kept to
        for buffer in [500, 1000, 2000].map(Duration::from_millis) {
            let bits = (f64::from(p.bits_per_second) * buffer.as_secs_f64()) as u64;
            let check = frame_stats::vbv_check(&frames, u64::from(p.bits_per_second), bits);
            eprintln!(
                "probe: buffer of {:.1} s ({:.0} kbit) at {:.0} kbit/s{}: {} frames larger than \
                 it held, lowest level {:.0} kbit",
                buffer.as_secs_f64(),
                bits as f64 / 1000.0,
                f64::from(p.bits_per_second) / 1000.0,
                if bits == u64::from(p.vbv_bits) {
                    " (the VBV asked for)"
                } else {
                    ""
                },
                check.underflows,
                check.lowest_bits as f64 / 1000.0
            );
        }
    }
    let Some(initial) = rate_control.peak_bits_per_second() else {
        return;
    };
    report_rc_gop(&frames, warm_ups);
    // Average QP of the pictures in [from, to), one decimal, or "-"
    let qp_avg = |from: Duration, to: Duration| {
        let qps: Vec<f64> = pictures
            .iter()
            .filter(|p| p.0 >= from && p.0 < to)
            .filter_map(|p| p.3.map(f64::from))
            .collect();
        if qps.is_empty() {
            "-".to_owned()
        } else {
            format!("{:.1}", qps.iter().sum::<f64>() / qps.len() as f64)
        }
    };
    // Per whole second from `start`: kbit/s, frames, average QP
    let seconds_line = |start: Duration, end: Option<Duration>| {
        let seconds = frame_stats::whole_seconds(&frames, start, end);
        let kbits: Vec<String> = seconds
            .iter()
            .map(|s| format!("{:.0}", s.bits as f64 / 1000.0))
            .collect();
        let fps: Vec<String> = seconds.iter().map(|s| s.frames.to_string()).collect();
        let qps: Vec<String> = (0..seconds.len() as u64)
            .map(|k| {
                let lo = start + Duration::from_secs(k);
                qp_avg(lo, lo + Duration::from_secs(1))
            })
            .collect();
        format!(
            "kbit/s [{}]; frames [{}]; QP [{}]",
            kbits.join(", "),
            fps.join(", "),
            qps.join(", ")
        )
    };
    // P-frame sizes of the pictures in [from, to)
    let p_sizes = |from: Duration, to: Option<Duration>| {
        Sizes::of(
            pictures
                .iter()
                .filter(|p| !p.1 && p.0 >= from && to.is_none_or(|to| p.0 < to))
                .map(|p| p.2),
        )
    };
    // What a rate's misc buffers carry (with its QP ceiling), and whether Mesa hands them to
    // the firmware
    let sent = |bps: u32, qp: Option<u32>, before: Option<(u32, Option<u32>)>| {
        let Some(p) = rate_control
            .with_peak(bps)
            .and_then(|rc| rc.params(MAX_FPS))
            .map(|p| p.with_max_qp(qp))
        else {
            return String::new();
        };
        let firmware = match before.and_then(|(b, qp)| {
            rate_control
                .with_peak(b)
                .and_then(|rc| rc.params(MAX_FPS))
                .map(|p| p.with_max_qp(qp))
        }) {
            None => "the session's first config".to_owned(),
            Some(old) if vaapi_encoder::rate::reaches_firmware(&old, &p) => {
                "new config to the firmware (the target changed)".to_owned()
            }
            Some(old) if old.max_qp != p.max_qp => format!(
                "stays in Mesa (same target): the QP ceiling {} -> {} too, if Mesa's reading \
                 holds",
                old.max_qp, p.max_qp
            ),
            Some(_) => "stays in Mesa (same target)".to_owned(),
        };
        format!(
            "sent: peak {}k, target {}k, QP {}-{}, VBV {:.0} kbit starting full; {firmware}",
            p.bits_per_second / 1000,
            p.mesa_target_bits_per_second() / 1000,
            p.min_qp,
            p.max_qp,
            f64::from(p.vbv_bits) / 1000.0
        )
    };
    let origin = frames.first().map_or(Duration::ZERO, |f| f.pts);
    // From the first frame (the viewer's IDR) until the first step: the starting rate
    let first = steps.first().map(|&(at, _)| at);
    eprintln!(
        "probe: start at {} kbit/s, {}; {}",
        initial / 1000,
        sent(initial, start_qp, None),
        seconds_line(origin, first)
    );
    eprintln!(
        "probe:   start: {}; P sizes: {}",
        qp_of(origin, first),
        p_sizes(origin, first)
    );
    let reports = frame_stats::step_report(&frames, steps, initial, GOP_FRAMES);
    for (n, r) in reports.iter().enumerate() {
        let next = steps.get(n + 1).map(|&(at, _)| at);
        eprintln!(
            "probe: step at {:.1} s, {} -> {} kbit/s: {}; {}; largest 0.5 s in its first second \
             {:.0} kbit (new VBV {:.0} kbit); IDRs {} ({} off the GOP); {}",
            r.at.saturating_sub(origin).as_secs_f64(),
            r.from_bps / 1000,
            r.to_bps / 1000,
            rate_effect(r),
            qp_effect(r.qp_effect),
            r.max_half_second_bits as f64 / 1000.0,
            r.vbv_bits as f64 / 1000.0,
            r.idrs,
            r.idrs_off_gop,
            qp_of(r.at, next)
        );
        let qp = step_qps.get(n).copied().flatten();
        let qp_before = match n {
            0 => start_qp,
            _ => step_qps.get(n - 1).copied().flatten(),
        };
        eprintln!(
            "probe:   {}",
            sent(r.to_bps, qp, Some((r.from_bps, qp_before)))
        );
        eprintln!("probe:   {}", seconds_line(r.at, next));
        eprintln!("probe:   P sizes: {}", p_sizes(r.at, next));
    }
}

/// A step's [`screen_capture::frame_stats::RateEffect`], for the step line.
#[cfg(feature = "diagnostics")]
fn rate_effect(r: &screen_capture::frame_stats::StepReport) -> String {
    use screen_capture::frame_stats::RateEffect;
    let kbit = |bits: usize| bits as f64 / 1000.0;
    match r.rate_effect {
        RateEffect::Shown(n) => format!("rate showed after {n} frames"),
        RateEffect::SameRate => "rate kept".to_owned(),
        RateEffect::AlreadyThere => "rate already under the new one before the step".to_owned(),
        RateEffect::NotWithin {
            threshold_bits,
            closest_bits,
        } if r.to_bps < r.from_bps => format!(
            "rate never fit the new one within the step (0.5 s at most {:.0} kbit, lowest {:.0})",
            kbit(threshold_bits),
            kbit(closest_bits)
        ),
        RateEffect::NotWithin {
            threshold_bits,
            closest_bits,
        } => format!(
            "rate never above the stream's before the step (0.5 s over {:.0} kbit, highest {:.0})",
            kbit(threshold_bits),
            kbit(closest_bits)
        ),
    }
}

/// A step's [`screen_capture::frame_stats::QpEffect`], for the step line.
#[cfg(feature = "diagnostics")]
fn qp_effect(effect: screen_capture::frame_stats::QpEffect) -> String {
    use screen_capture::frame_stats::{QP_MOVE, QpEffect};
    match effect {
        QpEffect::Moved {
            frames,
            after,
            from,
            to,
            since_idr,
        } => format!(
            "P-frame QP {from} -> {to} after {frames} frames ({} ms), {}",
            after.as_millis(),
            since_idr.map_or("no IDR in between".to_owned(), |k| format!(
                "{k} frames after the IDR that followed the step"
            ))
        ),
        QpEffect::Stayed { qp } => {
            format!("P-frame QP stayed within {} of {qp}", QP_MOVE - 1)
        }
        QpEffect::NotRead => "P-frame QP not read".to_owned(),
    }
}

/// Where Mesa's rate control GOP (see `vaapi_encoder::rate::mesa_rc_gop_frames`) restarts in
/// this recording. Mesa counts every picture of the VA context, the warm-up encodes before the
/// viewer's IDR included, and the recording starts at that IDR; a boundary is a hypothesis to
/// check against the rates, not a known reset.
#[cfg(feature = "diagnostics")]
fn report_rc_gop(frames: &[screen_capture::frame_stats::Frame], warm_ups: u32) {
    let length = vaapi_encoder::rate::mesa_rc_gop_frames(GOP_FRAMES);
    let origin = frames.first().map_or(Duration::ZERO, |f| f.pts);
    let boundaries: Vec<String> = rc_gop_restarts(frames.len(), warm_ups, length)
        .into_iter()
        .map(|i| {
            format!(
                "frame {i} at {:.1} s",
                frames[i].pts.saturating_sub(origin).as_secs_f64()
            )
        })
        .collect();
    eprintln!(
        "probe: Mesa's rate control GOP: {length} pictures (IDR period {GOP_FRAMES} x {}), \
         counted from the first encode ({warm_ups} warm-up before the viewer's IDR; one off if \
         the warm-up was skipped); restarts at: {}",
        length / GOP_FRAMES,
        if boundaries.is_empty() {
            "none within the recording".to_owned()
        } else {
            boundaries.join(", ")
        }
    );
}

/// Indexes (in a recording of `frames` pictures that starts after `warm_ups` other encodes)
/// of the pictures that start a new rate control GOP of `length` pictures.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
fn rc_gop_restarts(frames: usize, warm_ups: u32, length: u32) -> Vec<usize> {
    (1..frames)
        .filter(|&i| (i as u64 + u64::from(warm_ups)).is_multiple_of(u64::from(length.max(1))))
        .collect()
}

/// `--readback-bench`, phase 1: each read mode on a synthetic 1920x1080 NV12 surface (a byte
/// pattern, so the reads move real data), `per_mode` at 60 reads a second. No portal.
#[cfg(feature = "diagnostics")]
fn readback_bench_synthetic(per_mode: Duration) -> Result<(), String> {
    use screen_capture::readback_bench::{Mode, STRIP_ROWS, Summary, nv12_bytes, read_rows};
    use vaapi_encoder::libva::{self, Image, UsageHint};
    let (width, height) = (1920, 1080);
    let display = libva::Display::open().ok_or("could not open a VA-API display")?;
    let nv12 = display
        .query_image_formats()
        .map_err(|e| format!("vaQueryImageFormats: {e:?}"))?
        .into_iter()
        .find(|f| f.fourcc == libva::VA_FOURCC_NV12)
        .ok_or("the driver has no NV12 image format")?;
    let surface = display
        .create_surfaces(
            libva::VA_RT_FORMAT_YUV420,
            Some(libva::VA_FOURCC_NV12),
            width,
            height,
            Some(UsageHint::USAGE_HINT_VPP_WRITE),
            vec![()],
        )
        .map_err(|e| format!("vaCreateSurfaces: {e:?}"))?
        .pop()
        .ok_or("vaCreateSurfaces returned no surface")?;
    {
        // Written back to the surface (vaPutImage) when the image is dropped
        let mut image = Image::create_from(&surface, nv12, (width, height), (width, height))
            .map_err(|e| format!("mapping the synthetic surface: {e:?}"))?;
        for (i, byte) in image.as_mut().iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
    }
    eprintln!("probe: readback bench, phase 1: synthetic {width}x{height} NV12 surface");
    let period = Duration::from_secs(1) / 60;
    let count = (per_mode.as_secs_f64() * 60.0) as u32;
    for mode in Mode::READS {
        let rows = if mode == Mode::Strip {
            STRIP_ROWS
        } else {
            height
        };
        let start = Instant::now();
        let mut reads = Vec::with_capacity(count as usize);
        for k in 0..count {
            let due = start + period * k;
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            reads.push(read_rows(&surface, nv12, width, rows)?);
        }
        let summary = Summary::of(&reads).map_or("no reads".to_owned(), |s| s.to_string());
        eprintln!(
            "probe: readback bench, phase 1, {}: {} KB: {summary}",
            mode.label(),
            nv12_bytes(width, rows) / 1000
        );
    }
    Ok(())
}

/// `--idle-sweep`: the time of one encode after each pause in [`idle_sweep::schedule`]. Each
/// pause follows a burst of encodes at 30 fps that starts with an IDR (so frame_num never
/// wraps); the frame after the pause is a P-frame, uploaded before the pause so nothing touches
/// the GPU during it. The outputs are discarded.
#[cfg(feature = "diagnostics")]
fn idle_sweep() -> Result<(), String> {
    use screen_capture::idle_sweep::{self, BURST, BURST_INTERVAL, PAUSES, REPEATS};
    use vaapi_encoder::{
        rate::RateControl,
        vaapi::{Config, Encoder},
    };

    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    eprintln!(
        "probe: idle sweep: synthetic 1920x1080 frames, no capture, nothing written (frames go \
         to the VCE)"
    );
    let mut encoder = Encoder::open(&Config {
        width: 1920,
        height: 1080,
        fps: MAX_FPS,
        gop_frames: GOP_FRAMES,
        min_forced_idr_interval: MIN_FORCED_IDR_INTERVAL,
        bt709_vui: true,
        rate_control: RateControl::Cqp,
        max_qp: None,
        // The probe never overrides: its gate already requires an accepted kernel
        allow_unsafe_kernel: false,
    })
    .map_err(|e| format!("opening the encoder: {e}"))?;
    // Powers the VCE up, so the first burst measures the 30 fps cadence
    let time = encoder.warm_up().map_err(|e| e.to_string())?;
    eprintln!("probe: warm-up encode took {:.1} ms", ms(time));
    let mut index = 0u32;
    fn timed(encoder: &mut Encoder, index: &mut u32, idr: bool) -> Result<Duration, String> {
        let start = Instant::now();
        encoder
            .encode(*index, idr)
            .map_err(|e| format!("encoding frame {index}: {e}"))?;
        *index += 1;
        Ok(start.elapsed())
    }

    let order = idle_sweep::schedule(&PAUSES, REPEATS);
    let mut burst = Vec::new();
    let mut samples = Vec::new();
    for (i, &pause) in order.iter().enumerate() {
        for n in 0..BURST {
            let tick = Instant::now();
            encoder.upload_synthetic(index).map_err(|e| e.to_string())?;
            burst.push(timed(&mut encoder, &mut index, n == 0)?);
            if n + 1 < BURST {
                std::thread::sleep(BURST_INTERVAL.saturating_sub(tick.elapsed()));
            }
        }
        let idle_from = Instant::now();
        encoder.upload_synthetic(index).map_err(|e| e.to_string())?;
        std::thread::sleep(pause.saturating_sub(idle_from.elapsed()));
        let idle = idle_from.elapsed();
        let time = timed(&mut encoder, &mut index, false)?;
        eprintln!(
            "probe: {:>2}/{}: pause {:>4.0} ms (idle {:.1} ms): encode {:.2} ms",
            i + 1,
            order.len(),
            ms(pause),
            ms(idle),
            ms(time)
        );
        samples.push((pause, time));
    }

    let burst_median = idle_sweep::median(&burst).unwrap_or_default();
    let burst_max = burst.iter().max().copied().unwrap_or_default();
    eprintln!(
        "probe: at 30 fps (bursts, first one an IDR): {} encodes, median {:.2} ms, max {:.2} ms",
        burst.len(),
        ms(burst_median),
        ms(burst_max)
    );
    for summary in idle_sweep::summarize(&samples) {
        eprintln!("probe: {summary}");
    }
    eprintln!("probe: {} filler NALs dropped", encoder.filler_dropped());
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("capture-probe: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    //! Argument checks only: these tests never call `run`, so nothing opens the portal or
    //! touches the GPU.
    use super::*;
    use vaapi_encoder::rate::Mode;

    fn parse(line: &str) -> Result<Args, String> {
        parse_args(line.split_whitespace().map(str::to_owned))
    }

    fn refused(line: &str) -> String {
        match parse(line) {
            Ok(_) => panic!("accepted: {line}"),
            Err(e) => e,
        }
    }

    #[test]
    fn test_check_args_is_read() {
        let args = parse("--check-args --encode /tmp/x.h264 --rate-control vbr --bitrate 4000000")
            .expect("valid");
        assert!(args.check_args);
        assert!(uses_gpu(&args));
        let what = describe_run(&args);
        assert!(what.contains("encode on the VCE"), "{what}");
    }

    /// A new directory under the system's temporary one, removed on drop (outside any work
    /// tree on a normal system).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("capture-probe-test-{name}-{}", std::process::id()));
            std::fs::create_dir(&dir).expect("new temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn with_encode(path: &std::path::Path) -> Args {
        parse(&format!(
            "--check-args --encode {} --rate-control vbr",
            path.display()
        ))
        .expect("valid")
    }

    #[test]
    fn test_check_args_refuses_an_output_inside_a_work_tree() {
        // What the probe refused on 2026-11-15, now caught by --check-args: the harness'
        // results directory became a git work tree
        let dir = TempDir::new("worktree");
        std::fs::create_dir_all(dir.0.join("harness/.git")).expect("fake .git");
        std::fs::create_dir_all(dir.0.join("harness/results/run")).expect("run dir");
        let inside = with_encode(&dir.0.join("harness/results/run/out.h264"));
        let refused = check_output_paths(&inside).expect_err("inside a work tree");
        assert!(refused.contains("git work tree"), "{refused}");
        // This repository too
        let repo = with_encode(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("out.h264"));
        assert!(check_output_paths(&repo).is_err());
    }

    #[test]
    fn test_check_args_accepts_a_new_output_outside_a_work_tree() {
        let dir = TempDir::new("outside");
        let out = dir.0.join("out.h264");
        assert_eq!(check_output_paths(&with_encode(&out)), Ok(()));
        // The .pts.csv beside it is written too: one already there is refused
        std::fs::write(times_path(&out), b"x").expect("write");
        let refused = check_output_paths(&with_encode(&out)).expect_err("csv exists");
        assert!(refused.contains("already exists"), "{refused}");
        // A directory that does not exist
        let missing = with_encode(&dir.0.join("missing/out.h264"));
        assert!(check_output_paths(&missing).is_err());
    }

    #[test]
    fn test_the_rate_steps_script_line_is_valid() {
        // The exact arguments of ~/screensharing-netem/probe-rate-steps.sh, both sequences in
        // both modes
        for mode in ["vbr", "cbr"] {
            let short = parse(&format!(
                "--encode /tmp/x.h264 --rate-control {mode} --viewer 3-45 --seconds 48 \
                 --bitrate 4000000 --rate-steps 1M,4M,1M,4M,2M,4M --step-seconds 5"
            ))
            .expect("valid");
            assert_eq!(
                short.rate_steps,
                [
                    1_000_000, 4_000_000, 1_000_000, 4_000_000, 2_000_000, 4_000_000
                ]
            );
            assert!(describe_run(&short).contains("rate steps 1000k, 4000k"));

            let long = parse(&format!(
                "--encode /tmp/x.h264 --rate-control {mode} --viewer 3-51 --seconds 54 \
                 --bitrate 2000000 --rate-steps 4M,1M,4M --step-seconds 12"
            ))
            .expect("valid");
            assert_eq!(long.rate_steps, [4_000_000, 1_000_000, 4_000_000]);
            assert_eq!(long.rate_control.peak_bits_per_second(), Some(2_000_000));
            assert_eq!(long.rate_control.mode() == Mode::Cbr, mode == "cbr");
            // The last step (at 3 + 36 s) lasts 12 s before the viewer leaves at 51 s
            assert_eq!(long.viewer.1 - long.step_every * 4, long.viewer.0);
        }
    }

    #[test]
    fn test_the_qp_sequence_script_line_is_valid() {
        // probe-rate-steps.sh --sequence qp: 2000k with a QP ceiling of 46 from the start, then
        // 1000k/51, 1000k/42 (the same target: Mesa's reading says it stays in Mesa), 4000k/42,
        // 12 s each
        for mode in ["vbr", "cbr"] {
            let qp = parse(&format!(
                "--encode /tmp/x.h264 --rate-control {mode} --viewer 3-51 --seconds 54 \
                 --bitrate 2000000 --max-qp 46 --rate-steps 1M/51,1M/42,4M/42 --step-seconds 12"
            ))
            .expect("valid");
            assert_eq!(qp.max_qp, Some(46));
            assert_eq!(qp.rate_steps, [1_000_000, 1_000_000, 4_000_000]);
            assert_eq!(qp.step_max_qp, [Some(51), Some(42), Some(42)]);
            assert_eq!(qp.viewer.1 - qp.step_every * 4, qp.viewer.0);
            let what = describe_run(&qp);
            assert!(what.contains("QP ceiling 46"), "{what}");
            assert!(
                what.contains("1000k/QP 51, 1000k/QP 42, 4000k/QP 42"),
                "{what}"
            );
        }
        // A step without a QP goes back to the usual ceiling
        let mixed =
            parse("--encode /tmp/x.h264 --rate-control vbr --rate-steps 1M/30,2M").expect("valid");
        assert_eq!(mixed.step_max_qp, [Some(30), None]);
    }

    #[test]
    fn test_qp_ceilings_are_refused_where_they_cannot_work() {
        let high = refused("--encode /tmp/x.h264 --rate-control vbr --rate-steps 1M/52");
        assert!(high.contains("outside 26..=51"), "{high}");
        let low = refused("--encode /tmp/x.h264 --rate-control vbr --max-qp 20");
        assert!(low.contains("outside 26..=51"), "{low}");
        let word = refused("--encode /tmp/x.h264 --rate-control vbr --rate-steps 1M/high");
        assert!(word.contains("a QP ceiling is a number"), "{word}");
        let cqp = refused("--encode /tmp/x.h264 --max-qp 46");
        assert!(cqp.contains("cbr or vbr"), "{cqp}");
        let no_encode = refused("--rate-control vbr --max-qp 46");
        assert!(no_encode.contains("needs --encode"), "{no_encode}");
    }

    #[test]
    fn test_rate_steps_are_refused_where_they_cannot_work() {
        let cqp = refused("--encode /tmp/x.h264 --rate-steps 1M");
        assert!(cqp.contains("cbr or vbr"), "{cqp}");
        let no_encode = refused("--rate-control vbr --rate-steps 1M");
        assert!(no_encode.contains("needs --encode"), "{no_encode}");
        let too_late =
            refused("--encode /tmp/x.h264 --rate-control vbr --viewer 3-10 --rate-steps 1M,2M");
        assert!(too_late.contains("widen --viewer"), "{too_late}");
        let bad = refused("--bitrate 4M");
        assert!(bad.contains("--bitrate"), "{bad}");
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn test_readback_bench_arguments() {
        let args = parse("--check-args --readback-bench --bench-seconds 5").expect("valid");
        assert_eq!(args.readback_bench, Some(Duration::from_secs(5)));
        // 10 s baseline + 2 modes x 5 s + 2 s
        assert_eq!(args.seconds, 22);
        assert!(uses_gpu(&args));
        let what = describe_run(&args);
        assert!(what.starts_with("readback bench: phase 1"), "{what}");
        let default = parse("--readback-bench").expect("valid");
        assert_eq!(default.readback_bench, Some(Duration::from_secs(10)));
        assert_eq!(default.seconds, 32);
        let with_encode = refused("--readback-bench --encode /tmp/x.h264");
        assert!(with_encode.contains("not with --encode"), "{with_encode}");
        assert!(refused("--bench-seconds 0").contains("--bench-seconds"));
    }

    #[cfg(not(feature = "diagnostics"))]
    #[test]
    fn test_readback_bench_needs_the_diagnostics_build() {
        let e = refused("--readback-bench");
        assert!(e.contains("diagnostics"), "{e}");
    }

    #[test]
    fn test_rc_gop_restarts() {
        // 960 pictures a GOP, one warm-up before the recording: the 960th picture overall is
        // the recording's frame 959
        assert_eq!(rc_gop_restarts(1300, 1, 960), vec![959]);
        assert_eq!(rc_gop_restarts(1300, 0, 960), vec![960]);
        assert_eq!(rc_gop_restarts(2000, 1, 960), vec![959, 1919]);
        // The recording's first frame never counts as a restart, and a short one has none
        assert!(rc_gop_restarts(900, 0, 960).is_empty());
        assert!(rc_gop_restarts(0, 1, 960).is_empty());
    }

    #[test]
    fn test_gpu_modes_need_the_gate() {
        // Nothing but the CPU verification avoids the gate; the gate itself is tested in
        // vaapi_encoder::kernel
        let capture_only = parse("--seconds 5").expect("valid");
        assert!(uses_gpu(&capture_only));
        assert!(kernel::gpu_run_allowed("6.18.60-1-lts", None).is_err());
    }
}
