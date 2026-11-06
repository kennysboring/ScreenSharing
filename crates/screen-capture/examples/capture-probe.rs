//! Capture probe: portal + PipeWire DMA-BUF + import + VPP into the last-frame surface,
//! printing fps, VPP time and surface cache hits/misses every second.
//!
//! cargo run --release -p screen-capture --features capture --example capture-probe -- \
//!     [--seconds N] [--dump-frame /path/outside/git/frame.png] [--forget-screen] \
//!     [--encode /path/outside/git/out.h264 [--viewer FROM-TO]]
//!
//! `--encode` (3c) submits frames to the VCE: run it only on 6.18 LTS with your work saved. It
//! simulates one viewer between FROM and TO seconds (default 3-20): idle before and after, an
//! IDR when it joins, a 30 fps cap and 1 s keepalives while it watches.
//!
//! Diagnostics build (`--features capture,diagnostics`):
//! - `--count-identical N`: N seconds reading every frame back after the VPP, counting frames
//!   identical to the previous one;
//! - `--show-damage /path/outside/git/damage.png`: prints the damage rectangles of a few frames,
//!   counts the distinct ones, and writes one frame with them outlined.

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
use vaapi_encoder::{Nal, bitstream::nal_type, kernel};

/// The screen source's encoding settings (the same 3d will use)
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

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        seconds: 30,
        dump_frame: None,
        forget_screen: false,
        count_identical: false,
        show_damage: None,
        encode: None,
        viewer: (Duration::from_secs(3), Duration::from_secs(20)),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--seconds" => args.seconds = positive(it.next(), "--seconds")?,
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
            "--encode" => {
                args.encode = Some(it.next().ok_or("--encode needs a file path")?.into());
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
    Ok(args)
}

/// What the probe's encode sink saw.
struct Output {
    file: BufWriter<File>,
    frames: u64,
    idrs: u64,
    bytes: u64,
    first_pts: Option<Duration>,
    last_pts: Option<Duration>,
    /// Frames whose pts was not strictly after the previous frame's
    pts_violations: u64,
    write_error: Option<String>,
}

impl Output {
    fn take(&mut self, nal: &Nal, pts: Duration) {
        if nal_type(&nal.data) == Some(5) {
            self.idrs += 1;
        }
        if nal.last_in_frame {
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

async fn run() -> Result<(), String> {
    let args = parse_args()?;
    // Same lock as the encoder: this machine's GPU only runs this work on 6.18 LTS
    let release = kernel::running_release().map_err(|e| format!("kernel release: {e}"))?;
    if !kernel::encode_allowed(&release) {
        return Err(format!(
            "kernel {release}: only run on {}x (LTS)",
            kernel::SAFE_KERNEL_PREFIX
        ));
    }
    for path in [&args.dump_frame, &args.show_damage, &args.encode]
        .into_iter()
        .flatten()
    {
        dump::check_dump_path(path)?;
    }
    let store = TokenStore::from_env().map_err(|e| format!("restore token: {e}"))?;
    if args.forget_screen {
        store
            .forget()
            .map_err(|e| format!("forgetting the screen choice: {e}"))?;
        eprintln!("forgot the stored screen choice");
    }

    let output = match &args.encode {
        Some(path) => {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            eprintln!(
                "probe: encoding to {} (frames go to the VCE); viewer from {} s to {} s",
                path.display(),
                args.viewer.0.as_secs(),
                args.viewer.1.as_secs()
            );
            Some(Arc::new(Mutex::new(Output {
                file: BufWriter::new(file),
                frames: 0,
                idrs: 0,
                bytes: 0,
                first_pts: None,
                last_pts: None,
                pts_violations: 0,
                write_error: None,
            })))
        }
        None => None,
    };

    let mut portal = portal::open(&store)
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
            max_fps: MAX_FPS,
            gop_frames: GOP_FRAMES,
            min_forced_idr_interval: MIN_FORCED_IDR_INTERVAL,
            has_receivers: Box::new(move || (from..to).contains(&start.elapsed())),
            publish: Box::new(move |nal, pts| {
                // The lock is only held to record one NAL
                if let Ok(mut o) = sink.lock() {
                    o.take(&nal, pts);
                }
            }),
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
        },
    )
    .map_err(|e| format!("starting the capture thread: {e}"))?;

    // The simulated viewer asks for a keyframe when it subscribes, as a session does
    if output.is_some() {
        let control = control.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until((start + from).into()).await;
            eprintln!("probe: viewer subscribes");
            control.request_keyframe();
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
        if let Err(e) = o.file.flush() {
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
    }
    match joined {
        Ok(Ok(outcome)) => outcome.map_err(|reason| reason.to_string()),
        Ok(Err(_)) => Err("the capture thread panicked".to_owned()),
        Err(e) => Err(format!("waiting for the capture thread: {e}")),
    }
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
