//! The capture thread: owns the PipeWire loop and every VA object (they are `Rc`, not `Send`),
//! negotiates a BGRx DMA-BUF LINEAR stream from the portal's node, imports each PipeWire buffer
//! once (see [`SurfaceCache`]) and converts every frame with the VPP into the "last frame",
//! scaled down there to [`EncodeOptions::bounds`].
//!
//! With [`EncodeOptions`] the last frame is the encoder's input surface, and a [`FramePacer`]
//! decides when to encode it (new frame under a max-fps cap, requested IDR, 1 s keepalive, idle
//! without receivers) and with which pts (the capture time from `spa_meta_header`, or now for a
//! re-encode).
//!
//! The thread drives the PipeWire loop itself: `iterate` waits for an event or the pacer's next
//! deadline (at most 1 s), then one tick asks the pacer what to do. A loop timer could not be
//! re-armed from the stream callbacks (its source borrows the loop, the callbacks are
//! `'static`). Commands (stop, portal closed, keyframe) arrive through a `pipewire::channel`; a
//! loop timer prints statistics every second.

use crate::{
    damage::{self, Damage, DamageCounts, Rect},
    dump,
    params::{self, ModifierOffer},
    shutdown::{Shutdown, StopReason, StreamState},
    surfaces::SurfaceCache,
};
use pipewire as pw;
use pw::{
    loop_::Timeout,
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            format::{MediaSubtype, MediaType},
            format_utils,
            video::{VideoFlags, VideoFormat, VideoInfoRaw},
        },
        pod::Pod,
    },
};
use std::{
    cell::RefCell,
    io,
    os::fd::{BorrowedFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vaapi_encoder::{
    Nal,
    bitstream::{PIC_INIT_QP, nal_type, slice_qp},
    gpu::Card,
    libva::{self, Display, Image, Surface, UsageHint, VAImageFormat},
    pacer::{FramePacer, KEEPALIVE, Reason},
    rate::RateControl,
    scale::Bounds,
    schedule::{IdrReason, IdrRequests, IdrScheduler},
    vaapi::{Config as EncoderConfig, Encoder},
    vpp::{self, DRM_FORMAT_MOD_LINEAR, DmaBufLayout, DmaBufXrgb, Vpp},
};

/// The dump waits this long after the first frame, so the portal dialog is gone
const DUMP_AFTER: Duration = Duration::from_secs(2);
/// Longest wait in the loop: also how late a receiver change is seen without any other event
const MAX_WAIT: Duration = Duration::from_secs(1);
/// A header pts further from now than this is not on our clock (or is stale): use now
const MAX_PTS_LAG: Duration = Duration::from_secs(1);
const MAX_PTS_LEAD: Duration = Duration::from_millis(50);

pub enum Command {
    /// The app stops the capture (quitting, Ctrl+C)
    Stop,
    /// The portal closed the session: the user stopped sharing
    PortalClosed,
    /// A session asks for an IDR (it just subscribed, its browser sent a PLI/FIR, or it fell
    /// behind), sent at this time of [`monotonic_now`]'s clock (the pacer's)
    Keyframe(IdrReason, Duration),
    /// A new rate (same mode), carried by the next frame without an IDR, with a QP ceiling
    /// other than the usual one if given (the capture probe's measurements)
    SetRate(RateControl, Option<u32>),
    /// A viewer is joining while nobody receives: encode once and discard it, so the ~110 ms
    /// an encode costs after ~1 s idle is paid now and not on the viewer's first frame
    WarmUp,
}

/// Sends commands to the capture thread.
#[derive(Clone)]
pub struct CaptureControl(pw::channel::Sender<Command>);

impl CaptureControl {
    // Sending fails only if the thread already ended: nothing left to do then
    pub fn stop(&self) {
        let _ = self.0.send(Command::Stop);
    }

    pub fn portal_closed(&self) {
        let _ = self.0.send(Command::PortalClosed);
    }

    /// The request carries when it was sent: a join sent before the IDR then being encoded is
    /// served by it (`FramePacer::request_keyframe_sent`).
    pub fn request_keyframe(&self, reason: IdrReason) {
        let _ = self.0.send(Command::Keyframe(reason, monotonic_now()));
    }

    /// Changes the encoder's rate while it runs (the mode stays the one it opened with).
    pub fn set_rate(&self, rate_control: RateControl) {
        let _ = self.0.send(Command::SetRate(rate_control, None));
    }

    /// [`Self::set_rate`] with a QP ceiling other than the usual one (`None`: the usual one).
    pub fn set_rate_with_max_qp(&self, rate_control: RateControl, max_qp: Option<u32>) {
        let _ = self.0.send(Command::SetRate(rate_control, max_qp));
    }

    pub fn warm_up(&self) {
        let _ = self.0.send(Command::WarmUp);
    }
}

/// Encoding the captured frames (3c).
pub struct EncodeOptions {
    /// The largest picture to send: a larger capture is scaled down to it. `None`: as captured
    pub bounds: Option<Bounds>,
    /// Cap on encoded frames per second (30 for the screen source); also the level's rate
    pub max_fps: u32,
    pub gop_frames: u32,
    pub min_forced_idr_interval: Duration,
    pub rate_control: RateControl,
    /// A QP ceiling other than the usual one (see `vaapi_encoder::vaapi::Config`)
    pub max_qp: Option<u32>,
    /// Encode on a kernel that is not accepted (see `vaapi_encoder::vaapi::Config`)
    pub allow_unsafe_kernel: bool,
    /// Whether anyone receives the frames; without receivers nothing is encoded
    pub has_receivers: Box<dyn Fn() -> bool + Send>,
    /// Each NAL with the pts of its picture
    pub publish: Box<dyn FnMut(Nal, Duration) + Send>,
    /// Backpressure: the longest a NAL has been waiting in the receivers' send queues; over
    /// 100 ms new frames are skipped until it is under 33 ms, and a requested IDR waits for it
    /// (see `vaapi_encoder::pacer::FramePacer::poll_under`). `None`: no backpressure.
    pub queue_wait: Option<Box<dyn Fn() -> Duration + Send>>,
    /// Frames skipped for the queues, in all, for whoever reads it (the rate controller)
    pub skipped_total: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
}

/// The sizes of the picture, width and height: they differ when it is scaled down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sizes {
    pub captured: (u32, u32),
    pub sent: (u32, u32),
}

/// Called once with the negotiated sizes, when the capture is ready.
pub type OnFormat = Box<dyn FnOnce(Sizes) + Send>;

pub struct CaptureOptions {
    /// How often to print a statistics line
    pub stats_interval: Duration,
    pub on_format: Option<OnFormat>,
    /// Write one converted frame as PNG to this new file (checked with
    /// [`dump::check_dump_path`] beforehand)
    pub dump_frame: Option<PathBuf>,
    pub encode: Option<EncodeOptions>,
    /// Diagnostics: read every frame back after the VPP, hash it and count how many are
    /// identical to the previous one, by damage class
    #[cfg(feature = "diagnostics")]
    pub count_identical: bool,
    /// Diagnostics: print the damage rectangles of a few frames, count the distinct ones, and
    /// write one PNG (a new file, checked like `dump_frame`) with them outlined
    #[cfg(feature = "diagnostics")]
    pub show_damage: Option<PathBuf>,
    /// Diagnostics: read the tearing pattern from every captured DMA-BUF (after its implicit
    /// fence) and report torn, repeated and skipped frames and the latency against this
    /// generator log (`n,commit_ns`)
    #[cfg(feature = "diagnostics")]
    pub check_pattern: Option<PathBuf>,
    /// Diagnostics: write one line per captured picture (N, pts, verdict, fence) to this new
    /// file at the end (with `check_pattern`)
    #[cfg(feature = "diagnostics")]
    pub pattern_frames: Option<PathBuf>,
    /// Diagnostics: count intervals between consecutive captured frames' pts (no readback)
    #[cfg(feature = "diagnostics")]
    pub count_pts_gaps: bool,
    /// Diagnostics: read the converted picture back on this schedule, measuring the reads and
    /// what they do to the capture (see `readback_bench`)
    #[cfg(feature = "diagnostics")]
    pub readback_bench: Option<crate::readback_bench::Schedule>,
}

/// Statistics every second, nothing else: callers set what they need and fill the rest with
/// `..Default::default()` (so the diagnostics-only fields never need naming).
impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            stats_interval: Duration::from_secs(1),
            on_format: None,
            dump_frame: None,
            encode: None,
            #[cfg(feature = "diagnostics")]
            count_identical: false,
            #[cfg(feature = "diagnostics")]
            show_damage: None,
            #[cfg(feature = "diagnostics")]
            check_pattern: None,
            #[cfg(feature = "diagnostics")]
            pattern_frames: None,
            #[cfg(feature = "diagnostics")]
            count_pts_gaps: false,
            #[cfg(feature = "diagnostics")]
            readback_bench: None,
        }
    }
}

/// Starts the capture thread on the portal's node and PipeWire connection. The handle yields
/// how it ended ([`Shutdown::into_outcome`]).
pub fn spawn(
    node_id: u32,
    fd: OwnedFd,
    options: CaptureOptions,
) -> io::Result<(CaptureControl, JoinHandle<Result<(), StopReason>>)> {
    let (commands_tx, commands_rx) = pw::channel::channel();
    let handle = thread::Builder::new()
        .name("screen-capture".to_owned())
        .spawn(move || run(node_id, fd, commands_rx, options))?;
    Ok((CaptureControl(commands_tx), handle))
}

/// CLOCK_MONOTONIC, the clock of `spa_meta_header.pts` (when the producer fills it).
pub fn monotonic_now() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write into; CLOCK_MONOTONIC always exists on Linux
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(
        ts.tv_sec.max(0) as u64,
        ts.tv_nsec.clamp(0, 999_999_999) as u32,
    )
}

/// Where the VPP writes the last frame.
enum Target {
    /// A surface of our own (capture only)
    Surface(Surface<()>),
    /// The encoder's input surface
    Encoder(Box<Encoder>),
}

impl Target {
    fn surface(&self) -> &Surface<()> {
        match self {
            Target::Surface(surface) => surface,
            Target::Encoder(encoder) => encoder.input_surface(),
        }
    }
}

/// The negotiated picture: its VPP and where the last frame lives.
struct Picture {
    /// As captured: the size of the DMA-BUFs and of their damage
    captured: (u32, u32),
    /// Of the last frame, which is what is sent
    width: u32,
    height: u32,
    vpp: Vpp,
    target: Target,
}

/// The encoding side: the caller's options and the pacer.
struct Encoding {
    options: EncodeOptions,
    pacer: FramePacer,
    index: u32,
    /// The requests the next IDR serves, for its log line
    requests: IdrRequests,
}

impl Encoding {
    /// A new pacer starts idle and resumes with an IDR: used for a new encoder too.
    fn new_pacer(options: &EncodeOptions) -> FramePacer {
        FramePacer::new(
            options.max_fps,
            KEEPALIVE,
            // A viewer can lose the first IDR as a whole (item 46): a PLI after it is served
            // at once, not 1 s later
            IdrScheduler::new(options.gop_frames, options.min_forced_idr_interval)
                .with_first_idr_exempt(),
        )
    }
}

#[derive(Default)]
struct EncodeStats {
    frames: u64,
    idrs: u64,
    keepalives: u64,
    bytes: u64,
    /// Bytes of the IDR frames (SPS and PPS included)
    idr_bytes: u64,
    time: Duration,
    max_time: Duration,
    /// The first encode's time (warm-up encodes are not counted)
    first_time: Option<Duration>,
    /// QP of each frame's first slice (see `vaapi_encoder::bitstream::slice_qp`): sum, count,
    /// highest
    qp_sum: u64,
    qp_frames: u64,
    qp_max: Option<u8>,
    /// Frames that were due but not encoded (the sessions' queues were full)
    skipped: u64,
    /// Requested IDRs that waited for the sessions' queues
    idrs_held: u64,
}

impl EncodeStats {
    fn idr_avg_kb(&self) -> f64 {
        if self.idrs > 0 {
            self.idr_bytes as f64 / self.idrs as f64 / 1000.0
        } else {
            0.0
        }
    }

    fn p_avg_kb(&self) -> f64 {
        let p_frames = self.frames - self.idrs;
        if p_frames > 0 {
            (self.bytes - self.idr_bytes) as f64 / p_frames as f64 / 1000.0
        } else {
            0.0
        }
    }

    /// `QP avg 41.8, max 42`, or `QP -` without a QP read.
    fn qp(&self) -> String {
        match self.qp_max {
            Some(max) if self.qp_frames > 0 => format!(
                "QP avg {:.1}, max {max}",
                self.qp_sum as f64 / self.qp_frames as f64
            ),
            _ => "QP -".to_owned(),
        }
    }

    fn add_frame(
        &mut self,
        idr: bool,
        keepalive: bool,
        bytes: usize,
        time: Duration,
        qp: Option<u8>,
    ) {
        self.frames += 1;
        self.idrs += u64::from(idr);
        self.keepalives += u64::from(keepalive);
        self.bytes += bytes as u64;
        self.idr_bytes += if idr { bytes as u64 } else { 0 };
        self.time += time;
        self.max_time = self.max_time.max(time);
        self.first_time.get_or_insert(time);
        if let Some(qp) = qp {
            self.qp_sum += u64::from(qp);
            self.qp_frames += 1;
            self.qp_max = Some(self.qp_max.map_or(qp, |max| max.max(qp)));
        }
    }
}

/// `1600x900, target 6000 kbit/s`: what the encoder is set to now, at the end of its statistics
/// lines so that two tests can be compared. The target is the CBR rate or the VBR peak.
fn describe_encoder((width, height): (u32, u32), rate_control: RateControl) -> String {
    let rate = rate_control.peak_bits_per_second().map_or_else(
        || "fixed QP".to_owned(),
        |bps| format!("target {} kbit/s", bps / 1000),
    );
    format!("{width}x{height}, {rate}")
}

/// The QP of an encoded frame: its first slice's (see `vaapi_encoder::bitstream::slice_qp`).
fn frame_qp(nals: &[Nal]) -> Option<u8> {
    nals.iter()
        .find(|n| matches!(nal_type(&n.data), Some(1 | 5)))
        .and_then(|n| slice_qp(&n.data, PIC_INIT_QP))
}

#[derive(Default)]
struct Stats {
    first_frame: Option<Instant>,
    window_start: Option<Instant>,
    window_frames: u32,
    window_vpp: Duration,
    window_vpp_max: Duration,
    frames: u64,
    vpp_total: Duration,
    /// Buffers given back unread because a newer one was already queued
    superseded: u64,
    /// Buffers whose chunk said 0 bytes (converted anyway, counted to learn what the
    /// compositor sends)
    empty: u64,
    corrupted: u64,
    window_damage: DamageCounts,
    total_damage: DamageCounts,
    /// Frames without SPA_META_Header (no capture pts)
    window_no_header: u64,
    total_no_header: u64,
    /// now - header pts of the frames whose pts was used
    window_pts_lag: Duration,
    window_pts_lag_max: Duration,
    window_pts_used: u32,
    /// Header pts too far from now (another clock, or stale): now was used instead
    pts_unusable: u64,
    window_encode: EncodeStats,
    total_encode: EncodeStats,
    /// The encodes of the current second, for the per-second line (when the statistics
    /// interval is longer than a second)
    second_encode: EncodeStats,
    second_start: Option<Instant>,
    /// Header pts of the last converted frame, to measure the interval between frames. A long
    /// interval is a hole in the capture (no frame reached us) only with a compositor that
    /// delivers at a steady rate, as KWin does (60 fps even on a still screen). One that only
    /// delivers when the screen changes leaves long, legitimate intervals on a still screen.
    last_header_pts: Option<i64>,
    window_pts_gap_max: Duration,
    window_pts_gaps_long: u64,
    total_pts_gap_max: Duration,
    total_pts_gaps_long: u64,
}

impl Stats {
    fn reset_window(&mut self) {
        self.window_frames = 0;
        self.window_vpp = Duration::ZERO;
        self.window_vpp_max = Duration::ZERO;
        self.window_damage = DamageCounts::default();
        self.window_no_header = 0;
        self.window_pts_lag = Duration::ZERO;
        self.window_pts_lag_max = Duration::ZERO;
        self.window_pts_used = 0;
        self.window_encode = EncodeStats::default();
        self.window_pts_gap_max = Duration::ZERO;
        self.window_pts_gaps_long = 0;
    }

    /// The header pts (ns) of the next converted frame: tracks the interval since the last one.
    fn record_pts(&mut self, pts_ns: i64) {
        let gap = self
            .last_header_pts
            .and_then(|last| pts_ns.checked_sub(last))
            .and_then(|gap| u64::try_from(gap).ok())
            .filter(|&gap| gap > 0)
            .map(Duration::from_nanos);
        self.last_header_pts = Some(pts_ns);
        let Some(gap) = gap else { return };
        self.window_pts_gap_max = self.window_pts_gap_max.max(gap);
        self.total_pts_gap_max = self.total_pts_gap_max.max(gap);
        let long = u64::from(gap > LONG_PTS_GAP);
        self.window_pts_gaps_long += long;
        self.total_pts_gaps_long += long;
    }
}

/// Intervals between captured frames longer than this are counted in the statistics (a hole
/// in the capture with a steady-rate compositor such as KWin; normal on a still screen with
/// one that only delivers changes)
const LONG_PTS_GAP: Duration = Duration::from_millis(100);

/// Diagnostics: frames identical to the previous one (by hash after the VPP), by damage class.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct Identical {
    previous: Option<u64>,
    window_same: DamageCounts,
    window_changed: DamageCounts,
    total_same: DamageCounts,
    total_changed: DamageCounts,
    window_readback: Duration,
    window_readbacks: u32,
}

#[cfg(feature = "diagnostics")]
impl Identical {
    /// Starts a new interval; the totals and the previous hash stay.
    fn reset_window(&mut self) {
        self.window_same = DamageCounts::default();
        self.window_changed = DamageCounts::default();
        self.window_readback = Duration::ZERO;
        self.window_readbacks = 0;
    }
}

/// Diagnostics: where the compositor reports damage.
#[cfg(feature = "diagnostics")]
struct DamageView {
    png: Option<PathBuf>,
    printed: u32,
    distinct: std::collections::HashMap<Rect, u64>,
    /// Regions of the frame now in the last-frame surface
    last: Vec<Rect>,
}

#[cfg(feature = "diagnostics")]
const DAMAGE_FRAMES_TO_PRINT: u32 = 5;

/// DMA_BUF_IOCTL_SYNC (`_IOW('b', 0, struct dma_buf_sync)`) and its flags.
#[cfg(feature = "diagnostics")]
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
#[cfg(feature = "diagnostics")]
const DMA_BUF_SYNC_READ: u64 = 1;
#[cfg(feature = "diagnostics")]
const DMA_BUF_SYNC_END: u64 = 1 << 2;

#[cfg(feature = "diagnostics")]
#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

#[cfg(feature = "diagnostics")]
const LOCATE_BACKOFF_MIN: Duration = Duration::from_millis(200);
#[cfg(feature = "diagnostics")]
const LOCATE_BACKOFF_MAX: Duration = Duration::from_secs(2);

/// Diagnostics: the tearing pattern read from the captured DMA-BUFs.
#[cfg(feature = "diagnostics")]
struct PatternCapture {
    log: PathBuf,
    checker: crate::pattern_check::PatternChecker,
    last_locate: Option<Instant>,
    /// Wait before the next search: doubles after each failed one (a search reads the whole
    /// picture and is slow), back to the minimum once the pattern is found
    locate_backoff: Duration,
    /// Buffers whose implicit (write) fence had not signalled yet when they reached us,
    /// checked without waiting before the VPP
    window_fence_pending: u64,
    frames_csv: Option<PathBuf>,
    window_readback: Duration,
    window_reads: u32,
    errors: u64,
}

/// The per-second encoder line's interval.
const SECOND: Duration = Duration::from_secs(1);

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

struct State {
    display: Rc<Display>,
    nv12: VAImageFormat,
    shutdown: Shutdown,
    picture: Option<Picture>,
    /// Key: the pw_buffer address; layout: its fd and DMA-BUF geometry
    cache: SurfaceCache<usize, (RawFd, DmaBufLayout), Surface<DmaBufXrgb>>,
    buffers_added: u64,
    stats: Stats,
    on_format: Option<OnFormat>,
    dump: Option<PathBuf>,
    encoding: Option<Encoding>,
    #[cfg(feature = "diagnostics")]
    identical: Option<Identical>,
    #[cfg(feature = "diagnostics")]
    damage_view: Option<DamageView>,
    #[cfg(feature = "diagnostics")]
    pattern: Option<PatternCapture>,
    #[cfg(feature = "diagnostics")]
    pts_gaps: Option<crate::pts_gaps::PtsGaps>,
    #[cfg(feature = "diagnostics")]
    bench: Option<crate::readback_bench::Bench>,
}

/// What a dequeued buffer holds.
enum Incoming {
    Frame {
        fd: RawFd,
        stride: u32,
        offset: u32,
        maxsize: u32,
        empty: bool,
        /// Damage regions as listed (`None`: no damage metadata)
        regions: Option<Vec<Rect>>,
        /// `spa_meta_header.pts` in ns, when the header is there
        header_pts: Option<i64>,
    },
    Corrupted,
}

/// A frame that went through the VPP.
struct Converted {
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    damage: Damage,
    header_pts: Option<i64>,
    /// Diagnostics: the frame's damage rectangles
    #[cfg(feature = "diagnostics")]
    regions: Vec<Rect>,
    /// Diagnostics: the buffer's fd and layout, to read it on the CPU
    #[cfg(feature = "diagnostics")]
    dmabuf: (RawFd, DmaBufLayout),
}

/// Reads the first (only) data plane and the metadata of a dequeued buffer, checking
/// everything PipeWire hands over before using it.
///
/// # Safety
/// `buffer` must be a non-null buffer dequeued from the stream and not yet queued back.
unsafe fn read_buffer(buffer: *mut pw::sys::pw_buffer) -> Result<Incoming, String> {
    // SAFETY: the caller guarantees `buffer` is a live dequeued pw_buffer; every pointer below
    // is checked for null before it is dereferenced.
    let spa_buffer = unsafe { (*buffer).buffer };
    if spa_buffer.is_null() {
        return Err("PipeWire buffer without data".to_owned());
    }
    let spa_buffer = unsafe { &*spa_buffer };
    if spa_buffer.n_datas != 1 || spa_buffer.datas.is_null() {
        return Err(format!(
            "PipeWire buffer with {} data planes, expected 1",
            spa_buffer.n_datas
        ));
    }
    let data = unsafe { &*spa_buffer.datas };
    if data.type_ != spa::sys::SPA_DATA_DmaBuf {
        return Err(format!(
            "PipeWire buffer of data type {} instead of DMA-BUF",
            data.type_
        ));
    }
    if data.chunk.is_null() {
        return Err("PipeWire buffer without a chunk".to_owned());
    }
    let chunk = unsafe { &*data.chunk };
    if chunk.flags as u32 & spa::sys::SPA_CHUNK_FLAG_CORRUPTED != 0 {
        return Ok(Incoming::Corrupted);
    }
    let fd = RawFd::try_from(data.fd)
        .ok()
        .filter(|fd| *fd >= 0)
        .ok_or_else(|| format!("invalid DMA-BUF fd {}", data.fd))?;
    let stride = u32::try_from(chunk.stride)
        .ok()
        .filter(|s| *s > 0)
        .ok_or_else(|| format!("invalid DMA-BUF stride {}", chunk.stride))?;

    let (mut regions, mut header_pts) = (None, None);
    if spa_buffer.n_metas > 0 && !spa_buffer.metas.is_null() {
        // SAFETY: `metas` points to `n_metas` entries owned by the dequeued buffer
        let metas =
            unsafe { std::slice::from_raw_parts(spa_buffer.metas, spa_buffer.n_metas as usize) };
        for meta in metas.iter().filter(|m| !m.data.is_null()) {
            match meta.type_ {
                spa::sys::SPA_META_Header
                    if meta.size as usize >= size_of::<spa::sys::spa_meta_header>() =>
                {
                    // SAFETY: the meta holds at least one spa_meta_header
                    let header = unsafe {
                        meta.data
                            .cast::<spa::sys::spa_meta_header>()
                            .read_unaligned()
                    };
                    header_pts = Some(header.pts);
                }
                spa::sys::SPA_META_VideoDamage => {
                    let count = meta.size as usize / size_of::<spa::sys::spa_meta_region>();
                    let list = (0..count)
                        .map(|i| {
                            // SAFETY: `count` regions fit in the `size` bytes at `data`
                            let r = unsafe {
                                meta.data
                                    .cast::<spa::sys::spa_meta_region>()
                                    .add(i)
                                    .read_unaligned()
                            };
                            Rect {
                                x: r.region.position.x,
                                y: r.region.position.y,
                                width: r.region.size.width,
                                height: r.region.size.height,
                            }
                        })
                        .collect::<Vec<_>>();
                    regions = Some(list);
                }
                _ => {}
            }
        }
    }
    Ok(Incoming::Frame {
        fd,
        stride,
        offset: chunk.offset,
        maxsize: data.maxsize,
        empty: chunk.size == 0,
        regions,
        header_pts,
    })
}

/// Diagnostics: whether the buffer's implicit write fence is still pending, without waiting
/// (`poll` with a zero timeout). `None` if the buffer has no usable DMA-BUF fd.
///
/// # Safety
/// As [`read_buffer`].
#[cfg(feature = "diagnostics")]
unsafe fn peek_fence(buffer: *mut pw::sys::pw_buffer) -> Option<bool> {
    // SAFETY: the caller guarantees `buffer` is a live dequeued pw_buffer; pointers are checked
    let spa_buffer = unsafe { (*buffer).buffer.as_ref() }?;
    if spa_buffer.n_datas < 1 || spa_buffer.datas.is_null() {
        return None;
    }
    let data = unsafe { &*spa_buffer.datas };
    let fd = RawFd::try_from(data.fd).ok().filter(|fd| *fd >= 0)?;
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd; the fd stays open while the buffer is dequeued
    Some(unsafe { libc::poll(&mut pfd, 1, 0) } <= 0)
}

/// Imports a PipeWire DMA-BUF as a VA surface, with its own copy of the fd.
fn import(
    display: &Rc<Display>,
    fd: RawFd,
    layout: DmaBufLayout,
) -> Result<Surface<DmaBufXrgb>, String> {
    // SAFETY: the fd belongs to a PipeWire buffer that stays dequeued during this call
    let owned = unsafe { BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .map_err(|e| format!("duplicating the DMA-BUF fd: {e}"))?;
    let buffer = DmaBufXrgb::new(owned, layout).map_err(|e| e.to_string())?;
    vpp::import(display, buffer).map_err(|e| e.to_string())
}

impl State {
    /// A (new) format was negotiated: new VPP and last frame (the encoder's input surface when
    /// encoding, on the encoder's display), and a new pacer. Every imported surface belongs to
    /// the old buffers. The sizes, or `None` if nothing changed.
    fn configure(&mut self, captured: (u32, u32)) -> Result<Option<Sizes>, String> {
        if self
            .picture
            .as_ref()
            .is_some_and(|p| p.captured == captured)
        {
            // The same format again (PipeWire repeats it after fixation): keep everything;
            // buffers that change come through remove_buffer, or with a new layout
            return Ok(None);
        }
        let bounds = self.encoding.as_ref().and_then(|e| e.options.bounds);
        let sent = bounds.map_or(captured, |b| b.fit(captured.0, captured.1));
        let (width, height) = sent;
        self.cache.clear();
        self.picture = None;
        let target = match &mut self.encoding {
            Some(encoding) => {
                let o = &encoding.options;
                let encoder = Encoder::open(&EncoderConfig {
                    width,
                    height,
                    fps: o.max_fps,
                    gop_frames: o.gop_frames,
                    min_forced_idr_interval: o.min_forced_idr_interval,
                    // What the VPP writes
                    bt709_vui: true,
                    rate_control: o.rate_control,
                    max_qp: o.max_qp,
                    allow_unsafe_kernel: o.allow_unsafe_kernel,
                })
                .map_err(|e| format!("opening the encoder: {e}"))?;
                // Imports, VPP and encoder must share one VADisplay to share surfaces
                self.display = Rc::clone(encoder.display());
                // A new encoder starts with an IDR: a new pacer resumes with one
                encoding.pacer = Encoding::new_pacer(o);
                Target::Encoder(Box::new(encoder))
            }
            None => Target::Surface(
                self.display
                    .create_surfaces(
                        libva::VA_RT_FORMAT_YUV420,
                        Some(libva::VA_FOURCC_NV12),
                        width,
                        height,
                        Some(UsageHint::USAGE_HINT_ENCODER | UsageHint::USAGE_HINT_VPP_WRITE),
                        vec![()],
                    )
                    .map_err(|e| format!("creating the last-frame surface: {e:?}"))?
                    .pop()
                    .ok_or("vaCreateSurfaces returned no surface")?,
            ),
        };
        let vpp = Vpp::new(&self.display, width, height).map_err(|e| e.to_string())?;
        self.picture = Some(Picture {
            captured,
            width,
            height,
            vpp,
            target,
        });
        Ok(Some(Sizes { captured, sent }))
    }

    /// Imports (or reuses) the buffer's surface and converts it into the last frame.
    ///
    /// # Safety
    /// As [`read_buffer`].
    unsafe fn convert(
        &mut self,
        buffer: *mut pw::sys::pw_buffer,
    ) -> Result<Option<Converted>, String> {
        let State {
            display,
            picture,
            cache,
            stats,
            ..
        } = self;
        let Some(picture) = picture else {
            return Ok(None); // no format yet
        };
        let (width, height) = picture.captured;
        let (fd, stride, offset, maxsize, empty, regions, header_pts) =
            match unsafe { read_buffer(buffer) }? {
                Incoming::Corrupted => {
                    stats.corrupted += 1;
                    return Ok(None);
                }
                Incoming::Frame {
                    fd,
                    stride,
                    offset,
                    maxsize,
                    empty,
                    regions,
                    header_pts,
                } => (fd, stride, offset, maxsize, empty, regions, header_pts),
            };
        let damage = damage::classify(regions.as_deref(), width, height);
        stats.empty += u64::from(empty);
        stats.window_damage.add(damage);
        stats.total_damage.add(damage);
        stats.window_no_header += u64::from(header_pts.is_none());
        stats.total_no_header += u64::from(header_pts.is_none());
        if let Some(pts) = header_pts {
            stats.record_pts(pts);
        }
        // Some producers leave maxsize at 0 for DMA-BUFs: then the picture's own extent
        let size = if maxsize > 0 {
            maxsize
        } else {
            offset.saturating_add(stride.saturating_mul(height))
        };
        let layout = DmaBufLayout {
            width,
            height,
            stride,
            offset,
            size,
            modifier: DRM_FORMAT_MOD_LINEAR,
        };
        let surface = cache.get_or_import(buffer as usize, &(fd, layout), |(fd, layout)| {
            import(display, *fd, *layout)
        })?;

        let start = Instant::now();
        picture
            .vpp
            .convert(surface, picture.target.surface())
            .map_err(|e| e.to_string())?;
        let vpp_time = start.elapsed();

        stats.first_frame.get_or_insert(start);
        stats.frames += 1;
        stats.vpp_total += vpp_time;
        stats.window_frames += 1;
        stats.window_vpp += vpp_time;
        stats.window_vpp_max = stats.window_vpp_max.max(vpp_time);
        Ok(Some(Converted {
            damage,
            header_pts,
            #[cfg(feature = "diagnostics")]
            regions: regions
                .as_deref()
                .map(|r| damage::valid_regions(r).to_vec())
                .unwrap_or_default(),
            #[cfg(feature = "diagnostics")]
            dmabuf: (fd, layout),
        }))
    }

    /// The pts of a frame that just arrived: its header pts if it is on our clock and recent,
    /// else now.
    fn capture_pts(&mut self, header_pts: Option<i64>, now: Duration) -> Duration {
        let pts = header_pts
            .and_then(|ns| u64::try_from(ns).ok())
            .filter(|&ns| ns > 0)
            .map(Duration::from_nanos)
            .filter(|&pts| pts <= now + MAX_PTS_LEAD && now.saturating_sub(pts) <= MAX_PTS_LAG);
        let s = &mut self.stats;
        match pts {
            Some(pts) => {
                let lag = now.saturating_sub(pts);
                s.window_pts_lag += lag;
                s.window_pts_lag_max = s.window_pts_lag_max.max(lag);
                s.window_pts_used += 1;
                pts
            }
            None => {
                s.pts_unusable += 1;
                now
            }
        }
    }

    /// A converted frame is in the last-frame surface: tell the pacer.
    fn frame_arrived(&mut self, converted: &Converted) {
        if self.encoding.is_none() {
            return;
        }
        let now = monotonic_now();
        let pts = self.capture_pts(converted.header_pts, now);
        // TODO(optimization): KWin marks partial damage on ~98% of the frames of a still
        // screen whose pixels did not change (3b diagnostics), so every one counts as new here
        // and the 30 fps cap bounds the waste. Skipping frames identical to the last one (by
        // comparing only the damaged regions, option 2) depends on the damage-rectangle run.
        // Even then every frame still goes through the VPP into this surface (the keepalive
        // re-encodes the surface, which bounds a wrong "unchanged" to 500 ms): the dedupe
        // saves the encode, not the conversion. readback_bench measures what the comparison's
        // reads cost.
        if let Some(encoding) = &mut self.encoding {
            encoding.pacer.frame_arrived(pts);
        }
    }

    /// [`Command::WarmUp`]: a discarded encode, only while the pacer is idle. Then its next
    /// frame is an IDR, so no P-frame refers to the discarded one; once a receiver is seen
    /// that would no longer hold, so a late request is skipped. Not counted in the encode
    /// statistics.
    /// A new rate (and QP ceiling) for the running encoder and for any it reopens (after a
    /// format change).
    fn set_rate(&mut self, rate_control: RateControl, max_qp: Option<u32>) {
        let State {
            encoding, picture, ..
        } = self;
        if let Some(encoding) = encoding {
            encoding.options.rate_control = rate_control;
            encoding.options.max_qp = max_qp;
        }
        if let Some(Picture {
            target: Target::Encoder(encoder),
            ..
        }) = picture
            && let Err(e) = encoder.set_rate_control_with_max_qp(rate_control, max_qp)
        {
            eprintln!("capture: new rate refused: {e}");
        }
    }

    fn warm_up(&mut self) {
        let Some(encoding) = &self.encoding else {
            return;
        };
        if !encoding.pacer.is_idle() {
            eprintln!("capture: warm-up skipped: already encoding");
            return;
        }
        let Some(Picture {
            target: Target::Encoder(encoder),
            ..
        }) = &mut self.picture
        else {
            eprintln!("capture: warm-up skipped: no encoder yet");
            return;
        };
        match encoder.warm_up() {
            Ok(time) => eprintln!("capture: warm-up encode took {:.1} ms", ms(time)),
            // The next real encode reports the failure and stops the capture
            Err(e) => eprintln!("capture: warm-up encode failed: {e}"),
        }
    }

    /// One pacer step: receivers, then encode the last frame if it is due.
    fn tick(&mut self) -> Result<(), String> {
        let State {
            encoding,
            picture,
            stats,
            ..
        } = self;
        let Some(encoding) = encoding else {
            return Ok(());
        };
        let was_idle = encoding.pacer.is_idle();
        encoding
            .pacer
            .set_receivers((encoding.options.has_receivers)());
        if was_idle && !encoding.pacer.is_idle() {
            encoding.requests.record(IdrReason::Join, Instant::now());
        }
        if encoding.pacer.is_idle() != was_idle {
            eprintln!(
                "capture: {}",
                if was_idle {
                    "a receiver joined, resuming with an IDR"
                } else {
                    "no receivers, encoder idle"
                }
            );
        }
        let Some(Picture {
            target: Target::Encoder(encoder),
            ..
        }) = picture
        else {
            return Ok(());
        };
        let queue_wait = encoding
            .options
            .queue_wait
            .as_ref()
            .map_or(Duration::ZERO, |wait| wait());
        let (skipped_before, held_before) = (encoding.pacer.skipped(), encoding.pacer.idrs_held());
        let polled = encoding.pacer.poll_under(monotonic_now(), queue_wait);
        let skipped = encoding.pacer.skipped() - skipped_before;
        let held = encoding.pacer.idrs_held() - held_before;
        if skipped > 0 || held > 0 {
            for s in [
                &mut stats.window_encode,
                &mut stats.total_encode,
                &mut stats.second_encode,
            ] {
                s.skipped += skipped;
                s.idrs_held += held;
            }
            if let Some(total) = &encoding.options.skipped_total {
                total.fetch_add(skipped, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let Some(frame) = polled else {
            return Ok(());
        };
        let start = Instant::now();
        let nals = encoder
            .encode(encoding.index, frame.idr)
            .map_err(|e| format!("encoding: {e}"))?;
        let time = start.elapsed();
        if let Some(cause) = frame.idr_cause
            && let Some(line) =
                encoding
                    .requests
                    .served(cause, Instant::now(), std::time::SystemTime::now())
        {
            eprintln!("capture: {line}");
        }
        encoding.index = encoding.index.wrapping_add(1);
        let bytes: usize = nals.iter().map(|n| n.data.len()).sum();
        let qp = frame_qp(&nals);
        for s in [
            &mut stats.window_encode,
            &mut stats.total_encode,
            &mut stats.second_encode,
        ] {
            s.add_frame(
                frame.idr,
                frame.reason == Reason::Keepalive,
                bytes,
                time,
                qp,
            );
        }
        for nal in nals {
            (encoding.options.publish)(nal, frame.pts);
        }
        Ok(())
    }

    /// How long the loop may sleep: until the pacer's next deadline, at most [`MAX_WAIT`].
    fn wait(&self) -> Duration {
        let deadline = self.encoding.as_ref().and_then(|e| e.pacer.next_wakeup());
        match deadline {
            // Rounded up to whole ms (the loop's resolution) so it does not wake just before
            Some(at) => {
                let left = at.saturating_sub(monotonic_now());
                Duration::from_millis(left.as_micros().div_ceil(1000) as u64).min(MAX_WAIT)
            }
            None => MAX_WAIT,
        }
    }

    /// Diagnostics: one frame of the readback bench: counts it, and reads the picture back if
    /// the schedule says so. A read that fails is counted (the first one printed), not fatal.
    #[cfg(feature = "diagnostics")]
    fn bench_frame(&mut self, converted: &Converted, fence_before_vpp: Option<bool>) {
        use crate::readback_bench::{Mode, STRIP_ROWS, read_rows};
        let State {
            bench,
            picture,
            nv12,
            ..
        } = self;
        let (Some(bench), Some(picture)) = (bench.as_mut(), picture.as_ref()) else {
            return;
        };
        let pts = converted.header_pts.and_then(|ns| u64::try_from(ns).ok());
        let Some(mode) = bench.on_frame(Instant::now(), pts, fence_before_vpp) else {
            return;
        };
        let rows = match mode {
            Mode::Strip => STRIP_ROWS.min(picture.height),
            Mode::Full | Mode::Baseline => picture.height,
        };
        match read_rows(picture.target.surface(), *nv12, picture.width, rows) {
            Ok(took) => bench.record_read(mode, took),
            Err(e) => {
                bench.record_error(mode);
                eprintln!("capture: readback bench, {}: {e}", mode.label());
            }
        }
    }

    /// Diagnostics: reads the last frame back, hashes it and counts whether it is identical to
    /// the previous one.
    #[cfg(feature = "diagnostics")]
    fn check_identical(&mut self, damage: Damage) -> Result<(), String> {
        let (Some(identical), Some(picture)) = (self.identical.as_mut(), self.picture.as_ref())
        else {
            return Ok(());
        };
        let start = Instant::now();
        let (w, h) = (picture.width, picture.height);
        let image = Image::create_from(picture.target.surface(), self.nv12, (w, h), (w, h))
            .map_err(|e| format!("reading the NV12 surface back: {e:?}"))?;
        let va_image = *image.image();
        let hash = dump::hash_nv12(&dump::Nv12 {
            data: image.as_ref(),
            width: w as usize,
            height: h as usize,
            pitches: [va_image.pitches[0] as usize, va_image.pitches[1] as usize],
            offsets: [va_image.offsets[0] as usize, va_image.offsets[1] as usize],
        })
        .ok_or("the NV12 image is smaller than its pitches say")?;
        drop(image);
        identical.window_readback += start.elapsed();
        identical.window_readbacks += 1;
        if identical.previous.replace(hash) == Some(hash) {
            identical.window_same.add(damage);
            identical.total_same.add(damage);
        } else {
            identical.window_changed.add(damage);
            identical.total_changed.add(damage);
        }
        Ok(())
    }

    /// Diagnostics: reads the tearing pattern from the frame's DMA-BUF. The buffer is still
    /// dequeued. `poll(POLLIN)` waits for its implicit write fence (DMA_BUF_IOCTL_SYNC only
    /// handles cache coherency), then the mapping is read between SYNC_START and SYNC_END.
    #[cfg(feature = "diagnostics")]
    fn check_pattern(&mut self, converted: &Converted, fence_before_vpp: Option<bool>) {
        let Some(p) = self.pattern.as_mut() else {
            return;
        };
        p.window_fence_pending += u64::from(fence_before_vpp == Some(true));
        let start = Instant::now();
        let (fd, l) = converted.dmabuf;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // The VPP has already read the buffer (and synced), so its write fence is signalled by
        // now: this returns at once; it only guards the CPU read
        // SAFETY: `pfd` is one valid pollfd; the fd stays open while the buffer is dequeued
        unsafe { libc::poll(&mut pfd, 1, 200) };
        let len = l.size as usize;
        // SAFETY: a read-only shared mapping of the dma-buf, unmapped below
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            p.errors += 1;
            if p.errors == 1 {
                eprintln!(
                    "capture: cannot map the DMA-BUF: {}",
                    io::Error::last_os_error()
                );
            }
            return;
        }
        let sync = |flags: u64| {
            // SAFETY: DMA_BUF_IOCTL_SYNC takes a pointer to a dma_buf_sync
            unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC as _, &DmaBufSync { flags }) }
        };
        if sync(DMA_BUF_SYNC_READ) != 0 {
            p.errors += 1;
        }
        // SAFETY: the mapping is `len` bytes and lives until the munmap below
        let data = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
        let (w, h, stride, offset) = (l.width, l.height, l.stride as usize, l.offset as usize);
        let at = |data: &[u8], base: usize, x: u32, y: u32| {
            (x < w && y < h)
                .then(|| {
                    data.get(base + y as usize * stride + x as usize * 4 + 1)
                        .copied()
                })
                .flatten()
        };
        if p.checker.needs_locate()
            && p.last_locate
                .is_none_or(|t| t.elapsed() >= p.locate_backoff)
        {
            p.last_locate = Some(Instant::now());
            // The search reads much of the picture: from RAM, not the device mapping
            let end = (offset + stride * h as usize).min(len);
            let copy = data[offset.min(end)..end].to_vec();
            p.checker.locate(&|x, y| at(&copy, 0, x, y), w, h);
            p.locate_backoff = if p.checker.needs_locate() {
                (p.locate_backoff * 2).min(LOCATE_BACKOFF_MAX)
            } else {
                LOCATE_BACKOFF_MIN
            };
        }
        let pts_ns = converted.header_pts.and_then(|ns| u64::try_from(ns).ok());
        p.checker.check(
            &|x, y| at(data, offset, x, y),
            pts_ns,
            None,
            fence_before_vpp,
        );
        sync(DMA_BUF_SYNC_READ | DMA_BUF_SYNC_END);
        // SAFETY: `ptr` and `len` come from the mmap above; `data` is not used after this
        unsafe { libc::munmap(ptr, len) };
        p.window_readback += start.elapsed();
        p.window_reads += 1;
    }

    /// Diagnostics: records the frame's damage rectangles (and prints a few).
    #[cfg(feature = "diagnostics")]
    fn record_damage(&mut self, regions: &[Rect]) {
        let warmed_up = self
            .stats
            .first_frame
            .is_some_and(|t| t.elapsed() >= DUMP_AFTER);
        let Some(view) = self.damage_view.as_mut() else {
            return;
        };
        for r in regions {
            *view.distinct.entry(*r).or_default() += 1;
        }
        view.last = regions.to_vec();
        if warmed_up && view.printed < DAMAGE_FRAMES_TO_PRINT {
            view.printed += 1;
            let list: Vec<String> = regions
                .iter()
                .map(|r| format!("({}, {}, {}x{})", r.x, r.y, r.width, r.height))
                .collect();
            eprintln!(
                "capture:   damage of frame {}: {} rect(s) [x, y, width x height]: {}",
                self.stats.frames,
                regions.len(),
                list.join(" ")
            );
        }
    }

    /// [`describe_encoder`] of the running encoder; `-` without one.
    fn encoder_now(&self) -> String {
        match (&self.encoding, &self.picture) {
            (Some(e), Some(p)) => describe_encoder((p.width, p.height), e.options.rate_control),
            _ => "-".to_owned(),
        }
    }

    /// The encoder's last second, when the statistics interval is longer (the streamer's 10 s):
    /// frames, IDRs, skips, rate, P and IDR sizes, QP, size and target. Nothing while nothing was due.
    fn report_second(&mut self) {
        let now = Instant::now();
        let set_to = self.encoder_now();
        let s = &mut self.stats;
        let elapsed = s.second_start.replace(now).map(|t| now - t);
        let e = std::mem::take(&mut s.second_encode);
        let Some(elapsed) = elapsed else {
            return;
        };
        if self.encoding.is_none() || (e.frames == 0 && e.skipped == 0) {
            return;
        }
        eprintln!(
            "capture: second: {} frames ({} IDR, {} skipped), {:.0} kbit/s | P avg {:.1} KB, IDR \
             avg {:.1} KB | {} | {set_to}",
            e.frames,
            e.idrs,
            e.skipped,
            e.bytes as f64 * 8.0 / 1000.0 / elapsed.as_secs_f64(),
            e.p_avg_kb(),
            e.idr_avg_kb(),
            e.qp()
        );
    }

    /// One line of statistics for the last interval; resets the interval.
    fn report(&mut self) {
        let now = Instant::now();
        let window = self.stats.window_start.replace(now).map(|t| now - t);
        let set_to = self.encoder_now();
        #[cfg(feature = "diagnostics")]
        let identical = self.identical.as_mut();
        let s = &mut self.stats;
        let Some(window) = window else {
            // First tick: only starts the interval (frames before it are not in any line)
            s.reset_window();
            #[cfg(feature = "diagnostics")]
            if let Some(i) = identical {
                i.reset_window();
            }
            return;
        };
        let fps = f64::from(s.window_frames) / window.as_secs_f64();
        let vpp_avg = if s.window_frames > 0 {
            ms(s.window_vpp) / f64::from(s.window_frames)
        } else {
            0.0
        };
        eprintln!(
            "capture: {fps:5.1} fps | pts gap max {:.1} ms, over 100 ms {} | VPP avg \
             {vpp_avg:.2} ms, max {:.2} ms | cache {} hits, {} misses, {} surfaces, {} buffers \
             added | superseded {}, empty {}, corrupted {}",
            ms(s.window_pts_gap_max),
            s.window_pts_gaps_long,
            ms(s.window_vpp_max),
            self.cache.hits(),
            self.cache.misses(),
            self.cache.len(),
            self.buffers_added,
            s.superseded,
            s.empty,
            s.corrupted
        );
        eprintln!(
            "capture:   damage: {} | no header {}",
            s.window_damage, s.window_no_header
        );
        if let Some(encoding) = &self.encoding {
            let e = &s.window_encode;
            let lag_avg = if s.window_pts_used > 0 {
                ms(s.window_pts_lag) / f64::from(s.window_pts_used)
            } else {
                0.0
            };
            let encode_avg = if e.frames > 0 {
                ms(e.time) / e.frames as f64
            } else {
                0.0
            };
            // The P size and all after it go last: older readers of this line stop before them
            eprintln!(
                "capture:   encode: {} frames ({} IDR, avg {:.1} KB, {} keepalive), avg \
                 {encode_avg:.2} ms, max {:.2} ms, {:.0} kbit/s, {} | pts lag avg {lag_avg:.2} \
                 ms, max {:.2} ms, unusable {} | P avg {:.1} KB, {}, skipped {}, IDRs held {} | {set_to}",
                e.frames,
                e.idrs,
                e.idr_avg_kb(),
                e.keepalives,
                ms(e.max_time),
                e.bytes as f64 * 8.0 / 1000.0 / window.as_secs_f64(),
                if encoding.pacer.is_idle() {
                    "idle"
                } else {
                    "active"
                },
                ms(s.window_pts_lag_max),
                s.pts_unusable,
                e.p_avg_kb(),
                e.qp(),
                e.skipped,
                e.idrs_held
            );
        }
        s.reset_window();
        #[cfg(feature = "diagnostics")]
        if let Some(i) = identical {
            let readback = if i.window_readbacks > 0 {
                ms(i.window_readback) / f64::from(i.window_readbacks)
            } else {
                0.0
            };
            eprintln!(
                "capture:   identical to previous {} ({}) | changed {} ({}) | readback avg \
                 {readback:.2} ms",
                i.window_same.total(),
                i.window_same,
                i.window_changed.total(),
                i.window_changed
            );
            i.reset_window();
        }
        #[cfg(feature = "diagnostics")]
        if let Some(p) = &mut self.pattern {
            let readback = if p.window_reads > 0 {
                ms(p.window_readback) / f64::from(p.window_reads)
            } else {
                0.0
            };
            eprintln!(
                "capture:   pattern: {} | fence pending before the VPP {} | readback avg \
                 {readback:.2} ms",
                p.checker.take_window(),
                p.window_fence_pending
            );
            p.window_fence_pending = 0;
            p.window_readback = Duration::ZERO;
            p.window_reads = 0;
        }
        #[cfg(feature = "diagnostics")]
        if let Some(gaps) = &mut self.pts_gaps {
            eprintln!("capture:   {}", gaps.take_window());
        }
    }

    /// Writes the last frame as PNG once, when it is due.
    fn dump_if_due(&mut self) {
        if !self.warmed_up() {
            return;
        }
        if let Some(path) = self.dump.take() {
            match self.read_rgb() {
                Ok((w, h, rgb)) => self.write_png(&path, w, h, &rgb),
                Err(e) => eprintln!("capture: could not dump the frame: {e}"),
            }
        }
        #[cfg(feature = "diagnostics")]
        if let Some(path) = self.damage_view.as_mut().and_then(|v| v.png.take()) {
            let rects = self
                .damage_view
                .as_ref()
                .map(|v| v.last.clone())
                .unwrap_or_default();
            match self.read_rgb() {
                Ok((w, h, mut rgb)) => {
                    dump::outline_rects(&mut rgb, w as usize, h as usize, &rects, [255, 0, 255], 3);
                    eprintln!(
                        "capture:   damage PNG: {} rect(s) of frame {} outlined in magenta",
                        rects.len(),
                        self.stats.frames
                    );
                    self.write_png(&path, w, h, &rgb);
                }
                Err(e) => eprintln!("capture: could not write the damage PNG: {e}"),
            }
        }
    }

    fn warmed_up(&self) -> bool {
        self.stats
            .first_frame
            .is_some_and(|t| t.elapsed() >= DUMP_AFTER)
    }

    /// The last frame, read back and converted to packed RGB.
    fn read_rgb(&self) -> Result<(u32, u32, Vec<u8>), String> {
        let picture = self.picture.as_ref().ok_or("no picture yet")?;
        let (w, h) = (picture.width, picture.height);
        let image = Image::create_from(picture.target.surface(), self.nv12, (w, h), (w, h))
            .map_err(|e| format!("reading the NV12 surface back: {e:?}"))?;
        let va_image = *image.image();
        let rgb = dump::nv12_to_rgb(&dump::Nv12 {
            data: image.as_ref(),
            width: w as usize,
            height: h as usize,
            pitches: [va_image.pitches[0] as usize, va_image.pitches[1] as usize],
            offsets: [va_image.offsets[0] as usize, va_image.offsets[1] as usize],
        })
        .ok_or("the NV12 image is smaller than its pitches say")?;
        Ok((w, h, rgb))
    }

    fn write_png(&self, path: &Path, w: u32, h: u32, rgb: &[u8]) {
        let written = dump::encode_png(w, h, rgb)
            .ok_or_else(|| "PNG encoding failed".to_owned())
            .and_then(|png| {
                dump::write_new(path, &png).map_err(|e| format!("{}: {e}", path.display()))
            });
        match written {
            Ok(()) => eprintln!("capture: frame written to {}", path.display()),
            Err(e) => eprintln!("capture: could not write the PNG: {e}"),
        }
    }

    fn print_totals(&self) {
        let s = &self.stats;
        let elapsed = s.first_frame.map_or(Duration::ZERO, |t| t.elapsed());
        let vpp_avg = if s.frames > 0 {
            ms(s.vpp_total) / s.frames as f64
        } else {
            0.0
        };
        eprintln!(
            "capture: total {} frames in {:.1} s, pts gap max {:.1} ms, over 100 ms {} | VPP \
             avg {vpp_avg:.2} ms | cache {} hits, {} misses | superseded {}, empty {}, corrupted \
             {}",
            s.frames,
            elapsed.as_secs_f64(),
            ms(s.total_pts_gap_max),
            s.total_pts_gaps_long,
            self.cache.hits(),
            self.cache.misses(),
            s.superseded,
            s.empty,
            s.corrupted
        );
        eprintln!(
            "capture: total damage: {} | no header {}",
            s.total_damage, s.total_no_header
        );
        if self.encoding.is_some() {
            let e = &s.total_encode;
            // Of the current encoder (a resize opens a new one)
            let filler = match &self.picture {
                Some(Picture {
                    target: Target::Encoder(encoder),
                    ..
                }) => encoder.filler_dropped(),
                _ => 0,
            };
            eprintln!(
                "capture: total encoded {} frames ({} IDR, avg {:.1} KB, {} keepalive), {} bytes, \
                 first encode {:.2} ms, max {:.2} ms, filler NALs dropped {filler}, pts unusable \
                 {} | P avg {:.1} KB, {}, skipped {}, IDRs held {}",
                e.frames,
                e.idrs,
                e.idr_avg_kb(),
                e.keepalives,
                e.bytes,
                e.first_time.map_or(0.0, ms),
                ms(e.max_time),
                s.pts_unusable,
                e.p_avg_kb(),
                e.qp(),
                e.skipped,
                e.idrs_held
            );
        }
        #[cfg(feature = "diagnostics")]
        if let Some(bench) = &self.bench {
            let (w, h) = self
                .picture
                .as_ref()
                .map_or((1920, 1080), |p| (p.width, p.height));
            for line in bench.report(w, h) {
                eprintln!("capture: {line}");
            }
        }
        #[cfg(feature = "diagnostics")]
        if let Some(i) = &self.identical {
            eprintln!(
                "capture: total identical to previous {} ({}) | changed {} ({})",
                i.total_same.total(),
                i.total_same,
                i.total_changed.total(),
                i.total_changed
            );
        }
        #[cfg(feature = "diagnostics")]
        if let Some(view) = &self.damage_view {
            let mut distinct: Vec<_> = view.distinct.iter().collect();
            distinct.sort_by(|a, b| b.1.cmp(a.1).then(a.0.x.cmp(&b.0.x)));
            eprintln!(
                "capture: {} distinct damage rectangles; most frequent [x, y, width x height: \
                 frames]:",
                distinct.len()
            );
            for (r, n) in distinct.iter().take(10) {
                eprintln!(
                    "capture:   ({}, {}, {}x{}): {n}",
                    r.x, r.y, r.width, r.height
                );
            }
        }
        #[cfg(feature = "diagnostics")]
        if let Some(p) = &self.pattern {
            let commits = match crate::pattern_check::load_commit_log(&p.log) {
                Ok(commits) => Some(commits),
                Err(e) => {
                    eprintln!("capture: pattern log {}: {e}", p.log.display());
                    None
                }
            };
            for line in p.checker.report(commits.as_ref()) {
                eprintln!("capture: pattern {line}");
            }
            eprintln!("capture: pattern read errors {}", p.errors);
            if let Some(path) = &p.frames_csv {
                match p.checker.write_records(path) {
                    Ok(()) => eprintln!("capture: pattern frames written to {}", path.display()),
                    Err(e) => eprintln!("capture: pattern frames {}: {e}", path.display()),
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        if let Some(gaps) = &self.pts_gaps {
            for line in gaps.report() {
                eprintln!("capture: pts {line}");
            }
        }
    }
}

/// Records why to stop; the loop ends after the current iteration.
fn stop(state: &mut State, reason: StopReason) {
    state.shutdown.stop(reason);
}

/// Checks the negotiated format; returns the params to send next (fixation, or buffers and
/// metadata).
fn negotiate(state: &mut State, param: &Pod) -> Result<Vec<Vec<u8>>, String> {
    let mut info = VideoInfoRaw::default();
    info.parse(param)
        .map_err(|_| "could not parse the negotiated video format".to_owned())?;
    let flags = info.flags();
    if !flags.contains(VideoFlags::MODIFIER) {
        return Err("the compositor offered only shared memory; DMA-BUF is required".to_owned());
    }
    if info.modifier() != DRM_FORMAT_MOD_LINEAR {
        return Err(format!(
            "the compositor chose modifier 0x{:016x}; only LINEAR is supported",
            info.modifier()
        ));
    }
    if flags.contains(VideoFlags::MODIFIER_FIXATION_REQUIRED) {
        eprintln!("capture: fixating the LINEAR modifier");
        return Ok(vec![params::enum_format(ModifierOffer::Fixed)]);
    }
    if info.format() != VideoFormat::BGRx {
        return Err(format!(
            "negotiated {:?}; only BGRx is supported",
            info.format()
        ));
    }
    let size = info.size();
    let (width, height) = (size.width, size.height);
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(format!(
            "negotiated size {width}x{height}; NV12 needs even sides"
        ));
    }
    if let Some(sizes) = state.configure((width, height))? {
        let rate = info.framerate();
        let (w, h) = sizes.sent;
        eprintln!(
            "capture: negotiated {width}x{height} BGRx DMA-BUF LINEAR, framerate {}/{}{}{}",
            rate.num,
            rate.denom,
            if sizes.sent == sizes.captured {
                String::new()
            } else {
                format!(", scaled to {w}x{h}")
            },
            if state.encoding.is_some() {
                ", encoder open"
            } else {
                ""
            }
        );
        if let Some(on_format) = state.on_format.take() {
            on_format(sizes);
        }
    }
    let mut params = vec![params::buffers_param()];
    params.extend(params::meta_params());
    Ok(params)
}

fn mirror(state: &pw::stream::StreamState) -> StreamState {
    match state {
        pw::stream::StreamState::Error(e) => StreamState::Error(e.clone()),
        pw::stream::StreamState::Unconnected => StreamState::Unconnected,
        pw::stream::StreamState::Connecting => StreamState::Connecting,
        pw::stream::StreamState::Paused => StreamState::Paused,
        pw::stream::StreamState::Streaming => StreamState::Streaming,
    }
}

fn run(
    node_id: u32,
    fd: OwnedFd,
    commands: pw::channel::Receiver<Command>,
    options: CaptureOptions,
) -> Result<(), StopReason> {
    let failed = |what: &str, e: &dyn std::fmt::Display| StopReason::Failed(format!("{what}: {e}"));
    pw::init();
    let mainloop =
        pw::main_loop::MainLoopRc::new(None).map_err(|e| failed("PipeWire main loop", &e))?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).map_err(|e| failed("PipeWire context", &e))?;
    // The portal's fd is the only connection that can see the shared node
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|e| failed("PipeWire connection", &e))?;

    // Replaced by the encoder's display when encoding (see State::configure)
    let display = Card::find()
        .map_err(vaapi_encoder::Error::from)
        .and_then(|card| card.open())
        .map_err(|e| StopReason::Failed(e.to_string()))?;
    let nv12 = display
        .query_image_formats()
        .map_err(|e| failed("vaQueryImageFormats", &format!("{e:?}")))?
        .into_iter()
        .find(|f| f.fourcc == libva::VA_FOURCC_NV12)
        .ok_or_else(|| StopReason::Failed("the driver has no NV12 image format".to_owned()))?;
    let encoding = options.encode.map(|options| Encoding {
        pacer: Encoding::new_pacer(&options),
        options,
        index: 0,
        requests: IdrRequests::default(),
    });
    let state = Rc::new(RefCell::new(State {
        display,
        nv12,
        shutdown: Shutdown::new(),
        picture: None,
        cache: SurfaceCache::new(),
        buffers_added: 0,
        stats: Stats::default(),
        on_format: options.on_format,
        dump: options.dump_frame,
        encoding,
        #[cfg(feature = "diagnostics")]
        identical: options.count_identical.then(Identical::default),
        #[cfg(feature = "diagnostics")]
        pattern: options.check_pattern.map(|log| PatternCapture {
            log,
            checker: crate::pattern_check::PatternChecker::new(),
            last_locate: None,
            locate_backoff: LOCATE_BACKOFF_MIN,
            window_fence_pending: 0,
            frames_csv: options.pattern_frames,
            window_readback: Duration::ZERO,
            window_reads: 0,
            errors: 0,
        }),
        #[cfg(feature = "diagnostics")]
        pts_gaps: options.count_pts_gaps.then(crate::pts_gaps::PtsGaps::new),
        #[cfg(feature = "diagnostics")]
        bench: options
            .readback_bench
            .map(crate::readback_bench::Bench::new),
        #[cfg(feature = "diagnostics")]
        damage_view: options.show_damage.map(|png| DamageView {
            png: Some(png),
            printed: 0,
            distinct: Default::default(),
            last: Vec::new(),
        }),
    }));

    let stream = pw::stream::StreamRc::new(
        core,
        "screen-sharing",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| failed("PipeWire stream", &e))?;

    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed({
            let state = Rc::clone(&state);
            move |_, _, old, new| {
                eprintln!("capture: stream {old:?} -> {new:?}");
                state.borrow_mut().shutdown.on_stream_state(&mirror(&new));
            }
        })
        .param_changed({
            let state = Rc::clone(&state);
            move |stream, _, id, param| {
                let Some(param) = param else { return };
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let Ok((MediaType::Video, MediaSubtype::Raw)) = format_utils::parse_format(param)
                else {
                    return;
                };
                // The borrow ends before update_params, which may call back into the listener
                let params = {
                    let mut st = state.borrow_mut();
                    match negotiate(&mut st, param) {
                        Ok(params) => params,
                        Err(e) => return stop(&mut st, StopReason::Failed(e)),
                    }
                };
                if let Err(e) = stream.update_params(&mut params::pods(&params)) {
                    let reason = StopReason::Failed(format!("PipeWire update_params: {e}"));
                    stop(&mut state.borrow_mut(), reason);
                }
            }
        })
        .add_buffer({
            let state = Rc::clone(&state);
            move |_, _, _| state.borrow_mut().buffers_added += 1
        })
        .remove_buffer({
            let state = Rc::clone(&state);
            move |_, _, buffer| {
                state.borrow_mut().cache.remove(&(buffer as usize));
            }
        })
        .process({
            let state = Rc::clone(&state);
            move |stream, _| {
                // Keep only the newest frame; older queued ones go straight back
                let mut newest: *mut pw::sys::pw_buffer = ptr::null_mut();
                let mut superseded = 0;
                loop {
                    // SAFETY: dequeued from the stream calling us; each buffer is queued back
                    // below (the older ones right away, the newest after the conversion)
                    let next = unsafe { stream.dequeue_raw_buffer() };
                    if next.is_null() {
                        break;
                    }
                    if !newest.is_null() {
                        unsafe { stream.queue_raw_buffer(newest) };
                        superseded += 1;
                    }
                    newest = next;
                }
                if newest.is_null() {
                    return;
                }
                {
                    let mut st = state.borrow_mut();
                    st.stats.superseded += superseded;
                    // Diagnostics: is the implicit fence still pending as the buffer reaches
                    // us? Checked without waiting, so the VPP below runs as in production
                    #[cfg(feature = "diagnostics")]
                    let fence_before_vpp = if st.pattern.is_some() || st.bench.is_some() {
                        // SAFETY: `newest` is dequeued and only queued back after this
                        unsafe { peek_fence(newest) }
                    } else {
                        None
                    };
                    // SAFETY: `newest` is dequeued and only queued back after this
                    match unsafe { st.convert(newest) } {
                        Ok(Some(converted)) => {
                            st.frame_arrived(&converted);
                            #[cfg(feature = "diagnostics")]
                            {
                                if let (Some(gaps), Some(pts)) = (
                                    st.pts_gaps.as_mut(),
                                    converted.header_pts.and_then(|ns| u64::try_from(ns).ok()),
                                ) {
                                    gaps.add(pts);
                                }
                                st.check_pattern(&converted, fence_before_vpp);
                                st.record_damage(&converted.regions);
                                if let Err(e) = st.check_identical(converted.damage) {
                                    stop(&mut st, StopReason::Failed(e));
                                }
                                st.bench_frame(&converted, fence_before_vpp);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => stop(&mut st, StopReason::Failed(e)),
                    }
                }
                // The VPP has synced: the GPU is done reading, the compositor may reuse it
                unsafe { stream.queue_raw_buffer(newest) };
            }
        })
        .register()
        .map_err(|e| failed("PipeWire listener", &e))?;

    let _commands = commands.attach(mainloop.loop_(), {
        let state = Rc::clone(&state);
        move |command| {
            let mut st = state.borrow_mut();
            match command {
                Command::Stop => stop(&mut st, StopReason::Requested),
                Command::PortalClosed => {
                    st.shutdown.on_portal_closed();
                }
                Command::Keyframe(reason, sent) => {
                    if let Some(encoding) = &mut st.encoding {
                        let now = monotonic_now();
                        // Held for the sessions' queues at most as long as its reason allows;
                        // a join sent before the last IDR began is served by it
                        if encoding.pacer.request_keyframe_sent(reason, sent, now) {
                            encoding.requests.record(reason, Instant::now());
                        } else {
                            eprintln!(
                                "capture: keyframe: {} sent {:.0} ms ago, before the last IDR \
                                 began: served by it",
                                reason.label(),
                                now.saturating_sub(sent).as_secs_f64() * 1000.0
                            );
                        }
                    }
                }
                Command::WarmUp => st.warm_up(),
                Command::SetRate(rate_control, max_qp) => st.set_rate(rate_control, max_qp),
            }
        }
    });
    let timer = mainloop.loop_().add_timer({
        let state = Rc::clone(&state);
        move |_| {
            let mut st = state.borrow_mut();
            st.report();
            st.dump_if_due();
        }
    });
    timer
        .update_timer(Some(options.stats_interval), Some(options.stats_interval))
        .into_sync_result()
        .map_err(|e| failed("PipeWire timer", &e))?;
    // With a statistics line less often than every second, the encoder also gets one a second
    let second_timer = (options.stats_interval > SECOND).then(|| {
        let state = Rc::clone(&state);
        mainloop
            .loop_()
            .add_timer(move |_| state.borrow_mut().report_second())
    });
    if let Some(t) = &second_timer {
        t.update_timer(Some(SECOND), Some(SECOND))
            .into_sync_result()
            .map_err(|e| failed("PipeWire timer", &e))?;
    }

    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT,
            &mut params::pods(&[params::enum_format(ModifierOffer::Choice)]),
        )
        .map_err(|e| failed("PipeWire stream connect", &e))?;

    // Each iteration dispatches the events that arrived (frames, commands, the stats timer) or
    // returns at the pacer's deadline; the tick then encodes if something is due
    loop {
        let wait = state.borrow().wait();
        mainloop.loop_().iterate(Timeout::Finite(wait));
        let mut st = state.borrow_mut();
        if st.shutdown.reason().is_some() {
            break;
        }
        if let Err(e) = st.tick() {
            stop(&mut st, StopReason::Failed(e));
            break;
        }
    }

    // Disconnecting fires remove_buffer for every buffer: their surfaces drop here
    let _ = stream.disconnect();
    drop(timer);
    drop(listener);
    let mut st = state.borrow_mut();
    st.print_totals();
    std::mem::take(&mut st.shutdown).into_outcome()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    #[test]
    fn test_the_statistics_say_the_size_and_the_target() {
        let vbr = RateControl::Vbr {
            peak_bits_per_second: 6_000_000,
        };
        assert_eq!(
            describe_encoder((1600, 900), vbr),
            "1600x900, target 6000 kbit/s"
        );
        assert_eq!(
            describe_encoder((1280, 720), RateControl::Cqp),
            "1280x720, fixed QP"
        );
    }

    #[test]
    fn test_pts_gaps_in_the_statistics() {
        let mut s = Stats::default();
        let mut t = 5_000 * MS;
        s.record_pts(t);
        for gap in [17, 16, 120, 17, 483] {
            t += gap * MS;
            s.record_pts(t);
        }
        s.record_pts(t); // a repeated pts is not a gap
        assert_eq!(s.window_pts_gap_max, Duration::from_millis(483));
        assert_eq!(s.window_pts_gaps_long, 2);
        s.reset_window();
        assert_eq!(
            (s.window_pts_gap_max, s.window_pts_gaps_long),
            (Duration::ZERO, 0)
        );
        t += 30 * MS;
        s.record_pts(t);
        assert_eq!(s.window_pts_gap_max, Duration::from_millis(30));
        assert_eq!(s.total_pts_gap_max, Duration::from_millis(483));
        assert_eq!(s.total_pts_gaps_long, 2);
        // A pts that goes back (another clock after a restart) is not counted
        s.record_pts(t - 1_000 * MS);
        assert_eq!(s.total_pts_gaps_long, 2);
    }
}
