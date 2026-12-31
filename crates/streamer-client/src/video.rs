#[cfg(feature = "vaapi")]
use crate::encoder_slot::{EncoderSlot, EncoderThread, Joiner};
use crate::{
    pressure::{PressureSlot, QueuePressure},
    rtp::{RTP_HEADER_SIZE, RtpStamper},
    send_pacer::{Pacing, SendStats, TokenBucket, queue_limit},
};
use bytes::Bytes;
use rtc::media::io::h26x_reader::H26xSampleReader;
use std::{fs::File, io::BufReader, sync::Arc, time::Duration};
use tokio::{
    sync::{broadcast, mpsc::Receiver},
    time::{Instant, Interval, interval},
};
use webrtc::media_stream::track_local::{
    TrackLocal, TrackLocalEvent, static_rtp::TrackLocalStaticRTP,
};

#[derive(Default)]
pub struct KeyframeGate {
    open: bool,
}

impl KeyframeGate {
    pub fn should_send(&mut self, nal: Option<u8>) -> bool {
        if nal.is_none() {
            return false;
        }
        if self.open || nal == Some(7) {
            self.open = true;
            return true;
        }
        false
    }

    pub fn wait_for_keyframe(&mut self) {
        self.open = false
    }

    pub fn is_open(&self) -> bool {
        self.open
    }
}

/// One H.264 NAL unit without start code, as the source publishes it.
#[derive(Clone)]
pub struct EncodedFrame {
    pub data: Bytes,
    /// Capture time of the picture this NAL belongs to, on the source's own clock (any origin).
    /// SPS and PPS carry the pts of the IDR they precede. Sessions derive the RTP timestamp
    /// from it (see `rtp`), so every frame keeps its own time even at a variable frame rate.
    pub pts: Duration,
    /// Last NAL of its picture: the RTP marker goes on its last packet.
    pub last_in_frame: bool,
    /// When the source published it: a session's queue delay counts from here.
    pub published: std::time::Instant,
}

/// H.264 level of `TEST_VIDEO_PATH`: its SPS starts `42 c0 1f`, level_idc 31 (3.1).
pub const TEST_VIDEO_H264_LEVEL: u8 = 0x1f;

/// Why a session asks for a keyframe (logged by the encoder with the IDR that serves it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeReason {
    /// The session just subscribed
    Join,
    /// The browser sent a PLI or FIR
    Viewer,
    /// The session fell behind and dropped frames
    Lag,
    /// The viewer lost packets nothing will resend, before its PLI (see `proactive_idr`)
    Proactive,
}

/// The encoder's name for a [`KeyframeReason`].
#[cfg(feature = "vaapi")]
pub fn idr_reason(reason: KeyframeReason) -> vaapi_encoder::schedule::IdrReason {
    use vaapi_encoder::schedule::IdrReason;
    match reason {
        KeyframeReason::Join => IdrReason::Join,
        KeyframeReason::Viewer => IdrReason::Viewer,
        KeyframeReason::Lag => IdrReason::Lag,
        KeyframeReason::Proactive => IdrReason::Proactive,
    }
}

/// How a source takes a keyframe request: a channel to its encoder thread (std mpsc for the
/// test encoder, a PipeWire channel for the screen).
pub type RequestKeyframe = Arc<dyn Fn(KeyframeReason) + Send + Sync>;

/// The time now on the clock of a source's pts.
pub type CaptureClock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// The clock of a source whose pts count from `start`.
pub fn clock_since(start: std::time::Instant) -> CaptureClock {
    Arc::new(move || start.elapsed())
}

/// How a source's encoder takes a new rate (the CBR rate or the VBR peak) while it runs, and
/// the most it may be given (the `--bitrate`).
#[derive(Clone)]
pub struct RateSetter {
    pub ceiling_bps: u32,
    pub set: Arc<dyn Fn(u32) + Send + Sync>,
}

/// The encoder's current target rate (bit/s), as the sessions' NACK responders read it for their
/// resend budget; unknown (`None`) for a source without a rate (the test file, CQP).
#[derive(Clone, Default)]
pub struct TargetRate(Arc<std::sync::atomic::AtomicU32>);

impl TargetRate {
    pub fn get(&self) -> Option<u32> {
        match self.0.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            bps => Some(bps),
        }
    }

    pub fn set(&self, bps: u32) {
        self.0.store(bps, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The sessions' pacing, shared: the controller changes it with the encoder's rate.
#[derive(Clone)]
struct SharedPacing {
    current: Arc<tokio::sync::watch::Sender<Pacing>>,
    fps: u32,
    factor: f64,
}

/// Whether the whole transmission is stopping: what ends then ends because of that, and the
/// sessions say nothing about viewers leaving.
#[derive(Debug, Clone, Default)]
pub struct Ending(Arc<std::sync::atomic::AtomicBool>);

impl Ending {
    pub fn begin(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn begun(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// How a source warms its idle encoder up for a viewer about to join (see
/// [`FrameSource::viewer_joining`]).
pub type WarmUp = Arc<dyn Fn() + Send + Sync>;

/// Asks the frame source for an IDR. The source rate limits the requests; only a live encoder
/// can honor them, so for the test file this does nothing.
#[derive(Clone)]
pub struct KeyframeRequester(Plug);

/// The ways to the encoder behind a source, shared by its clones: another encoder can take the
/// place of one that ended ([`FrameSource::plug_in`]).
type Plug = Arc<std::sync::Mutex<Wires>>;

#[derive(Default)]
struct Wires {
    request: Option<RequestKeyframe>,
    warm_up: Option<WarmUp>,
    set_rate: Option<Arc<dyn Fn(u32) + Send + Sync>>,
    /// Between two encoders: a keyframe asked for waits for the next
    unplugged: bool,
    wanted: Option<KeyframeReason>,
}

impl KeyframeRequester {
    /// A no-op when the source cannot produce keyframes or its encoder thread is gone.
    pub fn request(&self, reason: KeyframeReason) {
        let request = {
            let mut wires = self.0.lock().unwrap();
            if wires.unplugged {
                wires.wanted = Some(reason);
            }
            wires.request.clone()
        };
        if let Some(request) = request {
            request(reason);
        }
    }
}

/// What a session needs from the shared frame source: the frames, the H.264 level they are
/// encoded at (announced in the SDP offer), and a way to ask for a keyframe.
#[derive(Clone)]
pub struct FrameSource {
    frames: broadcast::Sender<EncodedFrame>,
    plug: Plug,
    pacing: Option<SharedPacing>,
    /// The most the encoder's rate may be, if it can be set
    rate_ceiling_bps: Option<u32>,
    target: TargetRate,
    /// The sessions' send queues, for the encoder's backpressure (see `pressure`)
    pressure: Arc<QueuePressure>,
    /// Frames the encoder skipped for the queues, in all (a source with an encoder sets it)
    skipped: Arc<std::sync::atomic::AtomicU64>,
    h264_level: u8,
    /// For the sender reports (see `sender_report`)
    clock: CaptureClock,
    ending: Ending,
}

impl FrameSource {
    /// `keyframes`: the encoder thread's request channel, if the source has an encoder.
    pub fn new(
        frames: broadcast::Sender<EncodedFrame>,
        keyframes: Option<std::sync::mpsc::Sender<KeyframeReason>>,
        h264_level: u8,
    ) -> Self {
        let request = keyframes.map(|tx| -> RequestKeyframe {
            // Fails only if the encoder thread is gone: nothing to ask then
            Arc::new(move |reason| {
                let _ = tx.send(reason);
            })
        });
        Self::with_requester(frames, request, h264_level)
    }

    pub fn with_requester(
        frames: broadcast::Sender<EncodedFrame>,
        request: Option<RequestKeyframe>,
        h264_level: u8,
    ) -> Self {
        Self {
            frames,
            plug: Arc::new(std::sync::Mutex::new(Wires {
                request,
                ..Wires::default()
            })),
            pacing: None,
            rate_ceiling_bps: None,
            target: TargetRate::default(),
            pressure: QueuePressure::new(),
            skipped: Arc::default(),
            h264_level,
            clock: clock_since(std::time::Instant::now()),
            ending: Ending::default(),
        }
    }

    /// Set once the whole transmission is stopping.
    pub fn ending(&self) -> Ending {
        self.ending.clone()
    }

    /// The clock of the frames' pts. Without it they count from the source's creation, as the
    /// test file's do.
    #[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
    pub fn with_clock(mut self, clock: CaptureClock) -> Self {
        self.clock = clock;
        self
    }

    pub fn clock(&self) -> CaptureClock {
        Arc::clone(&self.clock)
    }

    /// Sessions pace their packets (see `send_pacer`) for a stream of `peak_bps` at `fps`, the
    /// bucket filling at `factor` times the rate; the pacing follows [`Self::rate_changed`].
    /// Without a peak (CQP) they write each frame's packets at once.
    #[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
    pub fn with_pacing(mut self, peak_bps: Option<u32>, fps: u32, factor: f64) -> Self {
        if let Some(peak) = peak_bps {
            self.target.set(peak);
        }
        self.pacing = peak_bps.map(|peak| SharedPacing {
            current: Arc::new(tokio::sync::watch::channel(Pacing::for_stream(peak, fps, factor)).0),
            fps,
            factor,
        });
        self
    }

    /// The current pacing, followed as it changes; `None` without pacing.
    pub fn pacing(&self) -> Option<tokio::sync::watch::Receiver<Pacing>> {
        self.pacing.as_ref().map(|p| p.current.subscribe())
    }

    /// The sessions' queues shared with an encoder that skips frames when they are full: the
    /// encoder reads `pressure`, and counts its skips in `skipped`.
    #[cfg_attr(not(feature = "screen"), allow(dead_code))]
    pub fn with_backpressure(
        mut self,
        pressure: Arc<QueuePressure>,
        skipped: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        self.pressure = pressure;
        self.skipped = skipped;
        self
    }

    /// The sessions' send queues (each session claims a slot).
    pub fn pressure(&self) -> Arc<QueuePressure> {
        Arc::clone(&self.pressure)
    }

    /// Frames the encoder skipped for the sessions' queues, in all.
    pub fn frames_skipped(&self) -> u64 {
        self.skipped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The encoder's target rate, followed as it changes.
    pub fn target_rate(&self) -> TargetRate {
        self.target.clone()
    }

    /// The encoder's rate changed to `peak_bps`, or whether keyframes pass at the pacer's boost
    /// (`keyframe_boost`, see `rate_adapt::RateController::keyframe_boost`): every session's
    /// bucket follows.
    pub fn rate_changed(&self, peak_bps: u32, keyframe_boost: bool) {
        self.target.set(peak_bps);
        if let Some(p) = &self.pacing {
            let pacing = Pacing::for_stream(peak_bps, p.fps, p.factor);
            p.current.send_replace(if keyframe_boost {
                pacing
            } else {
                pacing.without_keyframe_boost()
            });
        }
    }

    /// The pacer's factor (`--pacer-factor`), if the sessions pace.
    pub fn pacer_factor(&self) -> Option<f64> {
        self.pacing.as_ref().map(|p| p.factor)
    }

    /// A source whose encoder's rate can follow the viewers' links (see `rate_adapt`).
    #[cfg_attr(not(feature = "screen"), allow(dead_code))]
    pub fn with_rate_setter(mut self, rate: RateSetter) -> Self {
        self.rate_ceiling_bps = Some(rate.ceiling_bps);
        self.plug.lock().unwrap().set_rate = Some(rate.set);
        self
    }

    pub fn rate_setter(&self) -> Option<RateSetter> {
        let plug = Arc::clone(&self.plug);
        self.rate_ceiling_bps.map(|ceiling_bps| RateSetter {
            ceiling_bps,
            set: Arc::new(move |bps| {
                let set = plug.lock().unwrap().set_rate.clone();
                if let Some(set) = set {
                    set(bps);
                }
            }),
        })
    }

    /// The encoder is being replaced: what is asked of it meanwhile waits for the next.
    pub fn unplug(&self) {
        *self.plug.lock().unwrap() = Wires {
            unplugged: true,
            ..Wires::default()
        };
    }

    /// The encoder behind `new` takes the place of the one that ended, at the rate of now. The
    /// sessions, their pacing and what is known of their links stay as they are.
    pub fn plug_in(&self, new: &Self) {
        let wires = std::mem::take(&mut *new.plug.lock().unwrap());
        let set_rate = wires.set_rate.clone();
        let before = std::mem::replace(&mut *self.plug.lock().unwrap(), wires);
        if let (Some(set), Some(bps)) = (set_rate, self.target.get()) {
            set(bps);
        }
        if let Some(reason) = before.wanted {
            self.keyframe_requester().request(reason);
        }
    }

    /// Where the next encoder publishes (see `transmission::switching`).
    pub fn outlet(&self) -> crate::transmission::Outlet {
        crate::transmission::Outlet {
            frames: self.frames.clone(),
            pressure: Arc::clone(&self.pressure),
            skipped: Arc::clone(&self.skipped),
            rate_bps: self.target.get(),
        }
    }

    /// A source whose encoder can be warmed up ([`Self::viewer_joining`]).
    #[cfg_attr(not(feature = "screen"), allow(dead_code))]
    pub fn with_warm_up(self, warm_up: WarmUp) -> Self {
        self.plug.lock().unwrap().warm_up = Some(warm_up);
        self
    }

    /// A viewer joined, before its session subscribes. If nobody receives the frames, the
    /// encoder sits idle and its next encode would cost ~110 ms (the VCE powers down after
    /// ~1 s idle), holding up the capture: warm it up now. With receivers it is busy and
    /// warm already, and a discarded encode would break their stream, so nothing happens.
    pub fn viewer_joining(&self) {
        let warm_up = self.plug.lock().unwrap().warm_up.clone();
        if let Some(warm_up) = warm_up
            && self.frames.receiver_count() == 0
        {
            warm_up();
        }
    }

    /// A handle to ask for keyframes that does not keep the frame channel open.
    pub fn keyframe_requester(&self) -> KeyframeRequester {
        KeyframeRequester(Arc::clone(&self.plug))
    }

    /// level_idc of the stream (for example 31 for 3.1, 40 for 4.0).
    pub fn h264_level(&self) -> u8 {
        self.h264_level
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EncodedFrame> {
        self.frames.subscribe()
    }

    /// A frame of one NAL that starts with `nal`, to whoever is subscribed.
    #[cfg(test)]
    pub fn send_for_test(&self, nal: u8, pts: Duration) {
        self.send_sized_for_test(nal, 3, pts);
    }

    #[cfg(test)]
    pub fn send_sized_for_test(&self, nal: u8, size: usize, pts: Duration) {
        let mut data = vec![0x88; size];
        data[0] = nal;
        let _ = self.frames.send(EncodedFrame {
            data: Bytes::from(data),
            pts,
            last_in_frame: nal == 0x65,
            published: std::time::Instant::now(),
        });
    }
}

/// Forwards the browser's keyframe requests (PLI/FIR, see `keyframe`) from this session's track
/// to the source, through the same channel the subscription uses. Ends when the track is
/// unbound, that is when the connection closes.
fn spawn_keyframe_listener(track: Arc<TrackLocalStaticRTP>, keyframes: KeyframeRequester) {
    tokio::spawn(async move {
        while let Some(event) = track.poll().await {
            if let TrackLocalEvent::OnRtcpPacket(packets) = event
                && crate::keyframe::contains_keyframe_request(&packets)
            {
                println!("keyframe request from the viewer (PLI/FIR)");
                keyframes.request(KeyframeReason::Viewer);
            }
        }
    });
}

/// Default periodic GOP of the VA-API test source.
#[cfg(feature = "vaapi")]
pub const VAAPI_TEST_GOP_SECONDS: u32 = 2;

/// Largest periodic GOP: Mesa's VCE backend writes a 7-bit frame_num (128 values) and a GOP
/// must not wrap it (never tested on the VCE). Same as `vaapi_encoder::bitstream::MAX_FRAME_NUM`.
#[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
pub const MAX_GOP_FRAMES: u32 = 128;

#[cfg(feature = "vaapi")]
const _: () = assert!(MAX_GOP_FRAMES == vaapi_encoder::bitstream::MAX_FRAME_NUM);

/// Frames in a periodic GOP of `seconds` at `fps`.
#[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
pub fn gop_frames(seconds: u32, fps: u32) -> Result<u32, String> {
    let frames = seconds.saturating_mul(fps);
    if frames == 0 {
        return Err("--gop-seconds must be at least 1".to_owned());
    }
    if frames > MAX_GOP_FRAMES {
        return Err(format!(
            "--gop-seconds {seconds} gives {frames} frames at {fps} fps; at most \
             {MAX_GOP_FRAMES} (the VCE's frame_num has 7 bits), that is {} s",
            MAX_GOP_FRAMES / fps.max(1)
        ));
    }
    Ok(frames)
}

/// Synthetic VA-API source frame rate.
#[cfg(feature = "vaapi")]
const VAAPI_TEST_FPS: u32 = 30;

/// Starts the VA-API encoder thread on synthetic 1080p frames: a periodic IDR every
/// `gop_seconds`, at most one requested IDR per second, and `rate_control`. Fails if the
/// encoder cannot be opened, including on a kernel that is not accepted, or if another still runs
/// (`slot`).
#[cfg(feature = "vaapi")]
pub async fn start_vaapi_test_source(
    slot: &EncoderSlot,
    frames: broadcast::Sender<EncodedFrame>,
    gop_seconds: u32,
    rate_control: vaapi_encoder::rate::RateControl,
    pacer_factor: f64,
    allow_unsafe_kernel: bool,
) -> Result<(FrameSource, EncoderThread), crate::trouble::Trouble> {
    check_card(allow_unsafe_kernel)?;
    let gop_frames = gop_frames(gop_seconds, VAAPI_TEST_FPS)?;
    let (keyframe_tx, keyframe_rx) = std::sync::mpsc::channel();
    let (width, height) = (1920, 1080);
    let config = vaapi_encoder::vaapi::Config {
        width,
        height,
        fps: VAAPI_TEST_FPS,
        gop_frames,
        min_forced_idr_interval: Duration::from_secs(1),
        // The synthetic frame is limited range (luma 16-235) and the screen source sends this
        // same SPS, so the test pattern exercises it
        bt709_vui: true,
        rate_control,
        max_qp: None,
        allow_unsafe_kernel,
    };
    let publish = frames.clone();
    // With no session subscribed the encoder idles; the first subscriber's keyframe request
    // wakes it with an IDR
    let watch = frames.clone();
    let has_receivers = move || watch.receiver_count() > 0;
    let joiner = Joiner::start(slot.take().await.map_err(|e| e.detail)?)?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let start = std::time::Instant::now();
    let thread = vaapi_encoder::vaapi::spawn_test_source(
        config,
        start,
        keyframe_rx,
        has_receivers,
        move || stopped.load(std::sync::atomic::Ordering::Relaxed),
        move |nal, pts| {
            // Fails only if the last session left after the encoder checked: nothing to do
            let _ = publish.send(EncodedFrame {
                data: Bytes::from(nal.data),
                pts,
                last_in_frame: nal.last_in_frame,
                published: std::time::Instant::now(),
            });
        },
    )
    .map_err(|e| format!("VA-API source: {e}"))?;
    let joined = joiner.watch(thread);
    let (ended_tx, ended) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = ended_tx.send(match joined.await {
            Ok(Ok(())) => Ok(()),
            _ => Err("the encoder thread panicked".into()),
        });
    });
    let ask_to_stop = move || stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut encoder = EncoderThread::new(ask_to_stop, ended, slot.clone());
    // Without it the viewers just get no more frames
    encoder.ends_all = false;
    // The same level the encoder writes in its SPS (4.0 for 1080p30)
    let level = vaapi_encoder::bitstream::level_for(width, height, VAAPI_TEST_FPS) as u8;
    let request: RequestKeyframe = Arc::new(move |reason| {
        // Fails only if the encoder thread is gone: nothing to ask then
        let _ = keyframe_tx.send(idr_reason(reason));
    });
    let source = FrameSource::with_requester(frames, Some(request), level)
        .with_clock(clock_since(start))
        .with_pacing(
            rate_control.peak_bits_per_second(),
            VAAPI_TEST_FPS,
            pacer_factor,
        );
    Ok((source, encoder))
}

/// Which card encodes, and whether it may on this kernel, before anything is opened: an accepted
/// kernel, or another with `--allow-unsafe-kernel` (then a warning), on the cards it matters to.
#[cfg(feature = "vaapi")]
pub fn check_card(allow_unsafe_kernel: bool) -> Result<(), crate::trouble::Trouble> {
    use vaapi_encoder::{
        gpu::Card,
        kernel::{self, KernelCheck},
    };
    let card = Card::find()?;
    println!("graphics card: {card}");
    let check = card.check_kernel(kernel::running_release, allow_unsafe_kernel)?;
    if check == Some(KernelCheck::Overridden) {
        let release = kernel::running_release().unwrap_or_default();
        eprintln!(
            "WARNING: kernel {release} is not an accepted kernel ({}); encoding on the VCE \
             anyway (--allow-unsafe-kernel): it may hang the GPU",
            kernel::accepted_list()
        );
    }
    Ok(())
}

pub const TEST_VIDEO_PATH: &str = "test-assets/test.h264";
const H26X_FRAME_DURATION: Duration = Duration::from_millis(33);

/// Once the connection is up, subscribes this session to the shared frame source, asks it for a
/// keyframe and sends the frames to its track, starting at the next keyframe. Waits for as long as
/// the session is there: a phone waking up takes many seconds to connect, and giving up here would
/// leave it connected without a picture. One that never connects ends with its session (ICE's
/// Failed, or the viewer left).
pub fn start_session_video(
    track: Arc<TrackLocalStaticRTP>,
    mut stamper: RtpStamper,
    mut connected_rx: Receiver<()>,
    source: FrameSource,
    handshake: crate::handshake::SharedHandshake,
    presence: Presence,
    link: crate::feedback::SharedLink,
) {
    let ending = source.ending();
    let closing = Arc::clone(&presence.closing);
    tokio::spawn(async move {
        match connected_rx.recv().await {
            Some(()) => {
                // Subscribe only now, so no frames pile up while ICE is negotiating
                let frames_rx = source.subscribe();
                crate::feedback::update(&link, |c| {
                    c.subscribed_at = Some(std::time::Instant::now());
                });
                // This session's queue, as the encoder's backpressure sees it, while it is
                // healthy (see `pressure`)
                let slot = source.pressure().claim().map(Arc::new);
                match &slot {
                    Some(slot) => spawn_pressure_health(
                        Arc::downgrade(slot),
                        Arc::clone(&link),
                        Arc::clone(&closing),
                    ),
                    None => println!(
                        "video: over {} sessions: this one is not counted in the encoder's \
                         backpressure",
                        crate::pressure::SLOTS
                    ),
                }
                // The warm-up at join only helps if this comes within ~1 s of it
                if let Ok(h) = handshake.lock() {
                    println!("{}", h.line(Instant::now()));
                }
                let keyframes = source.keyframe_requester();
                // Two views of the pacing as the rate controller moves it: the bucket's, and
                // the queue limit's
                let mut pacing = source.pacing();
                let limit_pacing = source.pacing();
                // Holding a sender here would keep the channel from ever closing
                drop(source);
                // A live encoder starts a new GOP for us instead of making us wait for one
                keyframes.request(KeyframeReason::Join);
                // Later requests come from this session falling behind (below) and from the
                // browser when it loses the picture
                let on_lag = keyframes.clone();
                spawn_keyframe_listener(Arc::clone(&track), keyframes);

                let mut bucket = pacing.as_ref().map(|p| TokenBucket::new(*p.borrow()));
                // Locked only to record one NAL, never across an await
                let stats = Arc::new(std::sync::Mutex::new(SendStats::new(
                    std::time::Instant::now(),
                )));
                // Packets and their send times are decided before the future, which only owns
                // a handle to the track: the future does not borrow the closure and the task
                // stays Send. The times hold because frames are written one after the other.
                let write = |frame: EncodedFrame| {
                    // A new rate: the bucket changes shape, nothing scheduled is lost
                    if let (Some(pacing), Some(bucket)) = (pacing.as_mut(), bucket.as_mut())
                        && pacing.has_changed().unwrap_or(false)
                    {
                        bucket.set_pacing(*pacing.borrow_and_update());
                    }
                    let packets = stamper.packetize(&frame);
                    // A keyframe's NALs pass at the bucket's boost (see `send_pacer`)
                    let keyframe = is_keyframe_nal(nal_type(&frame.data));
                    let times = match (&packets, bucket.as_mut()) {
                        (Ok(packets), Some(bucket)) => bucket.schedule(
                            std::time::Instant::now(),
                            packets.iter().map(|p| RTP_HEADER_SIZE + p.payload.len()),
                            keyframe,
                        ),
                        _ => Vec::new(),
                    };
                    let track = Arc::clone(&track);
                    let stats = Arc::clone(&stats);
                    let closing = Arc::clone(&closing);
                    let published = frame.published;
                    async move {
                        // The packetizer's error is not kept: only its kind is reported
                        let packets =
                            packets.map_err(|_| SinkError::Failed("RTP packetizing".to_owned()))?;
                        let (count, mut bytes) = (packets.len(), 0);
                        for (i, packet) in packets.into_iter().enumerate() {
                            if let Some(&at) = times.get(i) {
                                tokio::time::sleep_until(Instant::from_std(at)).await;
                            }
                            // TODO(abs-send-time): stamp the extension here, when the packet
                            // leaves the pacer, not when it was built
                            bytes += RTP_HEADER_SIZE + packet.payload.len();
                            track
                                .write_rtp(packet)
                                .await
                                .map_err(|e| write_error(&closing, &e))?;
                        }
                        let now = std::time::Instant::now();
                        let delay = now.saturating_duration_since(published);
                        let line = stats
                            .lock()
                            .ok()
                            .and_then(|mut s| s.record(now, count, bytes, delay));
                        if let Some(line) = line {
                            println!("{line}");
                        }
                        Ok::<(), SinkError>(())
                    }
                };
                let current_pacing = move || limit_pacing.as_ref().map(|p| *p.borrow());
                let result = forward_frames_paced(
                    frames_rx,
                    || on_lag.request(KeyframeReason::Lag),
                    current_pacing,
                    || presence.is_away(),
                    slot.as_deref(),
                    write,
                )
                .await;
                if let Some(line) = end_message("video", &result)
                    && !ending.begun()
                {
                    println!("{line}");
                }
            }
            None if ending.begun() => {}
            None => println!("Connection closed before it was established"),
        }
    });
}

/// Every [`HEALTH_CHECK`](crate::pressure::HEALTH_CHECK) while the session holds its slot:
/// whether it counts in the encoder's backpressure, from its latest receiver report and whether
/// it is closing. Holds the slot weakly: the session's end frees it.
fn spawn_pressure_health(
    slot: std::sync::Weak<PressureSlot>,
    link: crate::feedback::SharedLink,
    closing: Closing,
) {
    tokio::spawn(async move {
        let mut health = crate::pressure::SessionHealth::new(std::time::Instant::now());
        let mut ticks = tokio::time::interval(crate::pressure::HEALTH_CHECK);
        loop {
            ticks.tick().await;
            let Some(slot) = slot.upgrade() else {
                return;
            };
            let last_report = crate::feedback::snapshot(&link).last_report.map(|r| r.at);
            let closing = closing.load(std::sync::atomic::Ordering::Relaxed);
            if let Some(line) =
                health.update(&slot, closing, last_report, std::time::Instant::now())
            {
                println!("{line}");
            }
        }
    });
}

/// Set when a session is going away: the viewer left (set before the peer connection is
/// closed) or the connection dropped. A failed write is then the expected end, not an error.
pub type Closing = Arc<std::sync::atomic::AtomicBool>;

/// Whether anyone is at the other end of a session.
#[derive(Clone, Default)]
pub struct Presence {
    pub closing: Closing,
    /// The viewer has no WebSocket that we know of: the server is down, or it lost its own. If its
    /// page is closed now nobody says so
    pub alone: Arc<std::sync::atomic::AtomicBool>,
}

impl Presence {
    /// Nobody answers there (ICE's Disconnected, after 5 s) and nobody could tell that the page was
    /// closed: nothing is sent until the connection is back. With the viewer's WebSocket there, the
    /// server tells, and the sending goes on as if nothing had happened.
    pub fn is_away(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.alone.load(Relaxed) && self.closing.load(Relaxed)
    }
}

/// Why a session's sink stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum SinkError {
    /// The session was closing: the viewer left
    Closed,
    /// Anything else, as the kind of failure only: webrtc's error text for a write to a
    /// stopped connection carries the whole RTP packet (about 2 KB), so it is never printed
    Failed(String),
}

/// The sink error for a failed RTP write: expected when the session is closing.
pub fn write_error(closing: &std::sync::atomic::AtomicBool, e: &webrtc::error::Error) -> SinkError {
    if closing.load(std::sync::atomic::Ordering::Relaxed) {
        SinkError::Closed
    } else {
        SinkError::Failed(write_error_kind(e))
    }
}

/// What kind of write failure `e` is, without its text. webrtc 0.21's write_rtp fails with
/// Error::Other, either "track is not binding yet" (unbound) or the Debug of a send error on
/// the connection's closed driver channel (which holds the packet).
fn write_error_kind(e: &webrtc::error::Error) -> String {
    let text = e.to_string();
    if text.starts_with("track is not binding") {
        "RTP write: track unbound".to_owned()
    } else if text.contains("SendError") {
        "RTP write: connection driver stopped".to_owned()
    } else {
        let debug = format!("{e:?}");
        let variant = debug.split(['(', ' ', '{']).next().unwrap_or("unknown");
        format!("RTP write: webrtc error {variant}")
    }
}

/// The line to print when a session's `media` (its video or audio) ends with `result`: one
/// informative line when the viewer left, the kind of failure otherwise, nothing on a clean end.
pub fn end_message(media: &str, result: &Result<(), SinkError>) -> Option<String> {
    match result {
        Ok(()) => None,
        Err(SinkError::Closed) => Some(format!("{media}: viewer left")),
        Err(SinkError::Failed(kind)) => Some(format!("Error sending {media}: {kind}")),
    }
}

/// Shortest time between two keyframe requests of one session after falling behind.
const LAG_REQUEST_INTERVAL: Duration = Duration::from_secs(1);

/// When a session that fell behind asks the source for a keyframe, instead of waiting for the
/// periodic one (up to one GOP, 4 s for the screen). At most one request per
/// [`LAG_REQUEST_INTERVAL`]; a lag inside it asks when it ends, unless an SPS came first.
#[derive(Default)]
struct LagRequests {
    last: Option<Instant>,
    pending: bool,
}

impl LagRequests {
    /// The session fell behind. Whether to ask now.
    fn lagged(&mut self, now: Instant) -> bool {
        self.pending = true;
        self.poll(now)
    }

    /// A frame arrived. Whether to ask now (a lag that had to wait).
    fn poll(&mut self, now: Instant) -> bool {
        if !self.pending
            || self
                .last
                .is_some_and(|t| now.duration_since(t) < LAG_REQUEST_INTERVAL)
        {
            return false;
        }
        self.pending = false;
        self.last = Some(now);
        true
    }

    /// An SPS arrived: the picture recovers without asking.
    fn keyframe_arrived(&mut self) {
        self.pending = false;
    }
}

/// How long a NAL may wait between the source and this session's sink (the channel, then the
/// session's pacing of the previous frames) is `send_pacer::queue_limit`: 300 ms plus the last
/// keyframe's own time through the bucket, at most 1 s. Beyond it the session drops frames
/// until the next keyframe and asks for one: on a slow link, falling further behind helps
/// nobody. The keyframe's own NALs (SPS, PPS, IDR slices) are never dropped.
fn is_keyframe_nal(nal: Option<u8>) -> bool {
    matches!(nal, Some(5 | 7 | 8))
}

/// The session fell behind (`what`): asks for a keyframe unless one was asked for less than
/// 1 s ago (see [`LagRequests`]).
fn fell_behind(lag: &mut LagRequests, request_keyframe: &mut impl FnMut(), what: &str) {
    let ask = lag.lagged(Instant::now());
    println!(
        "video: this viewer fell behind ({what}); {}",
        if ask {
            "asking for a keyframe"
        } else {
            "a keyframe was asked for less than 1 s ago, asking again later"
        }
    );
    if ask {
        request_keyframe();
    }
}

/// [`forward_frames_paced`] without pacing (the 300 ms limit alone): the tests of the gate and
/// the lag requests.
#[cfg(test)]
async fn forward_frames<E, F, Fut>(
    frames_rx: broadcast::Receiver<EncodedFrame>,
    request_keyframe: impl FnMut(),
    sink: F,
) -> Result<(), E>
where
    F: FnMut(EncodedFrame) -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    forward_frames_paced(frames_rx, request_keyframe, || None, || false, None, sink).await
}

/// Passes each frame from the source to `sink`, holding them back until an SPS. If the session
/// falls behind (the channel overflowed, or a NAL waited more than the queue limit for the
/// current pacing and the last keyframe's size, see `send_pacer::queue_limit`), waits for the
/// next SPS again and asks for one with `request_keyframe` (see [`LagRequests`]). A keyframe's
/// own NALs are never dropped for waiting. Ends when the source closes, or with the sink's
/// error (in production, a failed write: the viewer left). `slot` follows how long the oldest
/// frame not yet sent has waited (the encoder's backpressure, see `pressure`). While `away` (see
/// [`Presence::is_away`]) the frames are thrown away; then it goes on from a new keyframe.
///
/// The decisions live here and the I/O in `sink`, so they can be tested without WebRTC.
async fn forward_frames_paced<E, F, Fut>(
    mut frames_rx: broadcast::Receiver<EncodedFrame>,
    mut request_keyframe: impl FnMut(),
    current_pacing: impl Fn() -> Option<Pacing>,
    away: impl Fn() -> bool,
    slot: Option<&PressureSlot>,
    mut sink: F,
) -> Result<(), E>
where
    F: FnMut(EncodedFrame) -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    let mut gate = KeyframeGate::default();
    let mut lag = LagRequests::default();
    // The keyframe being received (from its SPS to its last NAL), and the last one's size
    let (mut keyframe_bytes, mut last_keyframe_bytes) = (None::<usize>, 0);
    let mut was_away = false;

    loop {
        // About to wait for a frame with none left behind: nothing waits
        if let Some(slot) = slot
            && frames_rx.is_empty()
        {
            slot.empty();
        }
        match frames_rx.recv().await {
            Ok(frame) => {
                if away() {
                    if !was_away {
                        println!("video: nobody answers there: not sending until it is back");
                    }
                    was_away = true;
                    gate.wait_for_keyframe();
                    continue;
                }
                if std::mem::take(&mut was_away) {
                    fell_behind(&mut lag, &mut request_keyframe, "it was away");
                }
                if let Some(slot) = slot {
                    slot.waiting_since(frame.published);
                }
                let nal = nal_type(&frame.data);
                if nal == Some(7) {
                    lag.keyframe_arrived();
                    keyframe_bytes = Some(0);
                } else if lag.poll(Instant::now()) {
                    println!("video: asking for a keyframe (deferred after falling behind)");
                    request_keyframe();
                }
                if let Some(bytes) = keyframe_bytes.as_mut() {
                    *bytes += frame.data.len();
                    if frame.last_in_frame {
                        last_keyframe_bytes = *bytes;
                        keyframe_bytes = None;
                    }
                }
                // A keyframe starts a new GOP: always worth sending, however late
                let waited = frame.published.elapsed();
                let limit = queue_limit(current_pacing(), last_keyframe_bytes);
                if gate.is_open() && !is_keyframe_nal(nal) && waited > limit {
                    gate.wait_for_keyframe();
                    let what = format!("a NAL waited {} ms", waited.as_millis());
                    fell_behind(&mut lag, &mut request_keyframe, &what);
                    continue;
                }
                if !gate.should_send(nal) {
                    continue;
                }
                sink(frame).await?;
            }
            // Frames were dropped, so the next P-frames lack their reference: wait for an SPS
            Err(broadcast::error::RecvError::Lagged(dropped)) => {
                gate.wait_for_keyframe();
                let what = format!("{dropped} NALs dropped");
                fell_behind(&mut lag, &mut request_keyframe, &what);
            }
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

/// Returns the H.264 NAL unit type (the low 5 bits of the first byte), or `None` if `data` is
/// empty.
pub fn nal_type(data: &[u8]) -> Option<u8> {
    data.first().map(|byte| byte & 0x1f)
}

/// Sends the test video to `tx` in the background, starting over each time the file ends.
/// Stops if the file cannot be read or has no frames, or when the task is aborted.
pub fn start_test_source(
    tx: broadcast::Sender<EncodedFrame>,
    path: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // One ticker and one frame count for every pass, so the pace and the pts carry on
        // across the restart
        let mut ticker = interval(H26X_FRAME_DURATION);
        let mut frames = 0u32;
        loop {
            match send_file_once(&tx, &path, &mut ticker, &mut frames).await {
                // Without this check an empty file would restart forever without waiting
                Ok(0) => {
                    eprintln!("Test video has no frames: {path}");
                    return;
                }
                Ok(_) => continue,
                Err(e) => {
                    eprintln!("Error reading the test video: {e}");
                    return;
                }
            }
        }
    })
}

/// `frames` counts the pictures sent so far; picture n gets pts n x 33 ms, and the SPS/PPS before
/// an IDR get the IDR's pts.
async fn send_file_once(
    tx: &broadcast::Sender<EncodedFrame>,
    path: &str,
    ticker: &mut Interval,
    frames: &mut u32,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    let file = File::open(path)?;
    let mut video_reader = H26xSampleReader::new(BufReader::new(file), 1_048_576, false);

    let mut sent = 0;
    loop {
        let sample = match video_reader.next_sample() {
            Ok(sample) => sample,
            Err(webrtc::error::Error::ErrIoEOF) => return Ok(sent),
            Err(e) => return Err(e.into()),
        };

        // No receivers is not an error: the source keeps its pace for whoever joins later
        let _ = tx.send(EncodedFrame {
            data: sample.data,
            pts: H26X_FRAME_DURATION * *frames,
            // The reader marks as timed the NAL that completes a picture
            last_in_frame: sample.timed,
            published: std::time::Instant::now(),
        });
        sent += 1;

        if sample.timed {
            *frames += 1;
            ticker.tick().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "streamer-client-{}-{}-{name}",
            std::process::id(),
            rand::random::<u32>()
        ))
    }

    #[test]
    fn test_nal_type() {
        // First bytes of real samples from test-assets/test.h264
        assert_eq!(nal_type(&[0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00]), Some(7)); // SPS
        assert_eq!(nal_type(&[0x68, 0xcb, 0x83, 0xcb, 0x20]), Some(8)); // PPS
        assert_eq!(nal_type(&[0x65, 0x88, 0x84, 0x0b, 0xf2, 0x62]), Some(5)); // IDR
        assert_eq!(nal_type(&[0x41, 0x9a, 0x38, 0x17, 0xe0, 0x61]), Some(1)); // P-frame
        assert_eq!(nal_type(&[0x25]), Some(5)); // IDR with a different nal_ref_idc
        assert_eq!(nal_type(&[0x06]), Some(6)); // SEI
        assert_eq!(nal_type(&[]), None);
    }

    /// Feeds each NAL type through the gate and returns what it decided for each one.
    fn feed(gate: &mut KeyframeGate, nals: &[u8]) -> Vec<bool> {
        nals.iter()
            .map(|&nal| gate.should_send(Some(nal)))
            .collect()
    }

    /// Nothing for a viewer that is not there, and then a whole picture, asked for at once.
    #[tokio::test]
    async fn test_while_away_nothing_is_sent_and_then_from_a_keyframe() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        let (tx, rx) = broadcast::channel(32);
        let source = FrameSource::new(tx, None, TEST_VIDEO_H264_LEVEL);
        let (away, asked) = (AtomicBool::new(false), AtomicUsize::new(0));
        let sent = std::sync::Mutex::new(Vec::new());
        let session = forward_frames_paced(
            rx,
            || {
                asked.fetch_add(1, Relaxed);
            },
            || None,
            || away.load(Relaxed),
            None,
            |frame: EncodedFrame| {
                sent.lock().unwrap().push(nal_type(&frame.data).unwrap());
                std::future::ready(Ok::<(), ()>(()))
            },
        );
        let test = async {
            for (gone, nals) in [
                (false, vec![7, 8, 5, 1]),
                (true, vec![1, 7, 8, 5, 1]),
                (false, vec![1, 1, 7, 8, 5, 1]),
            ] {
                away.store(gone, Relaxed);
                for nal in nals {
                    source.send_for_test(nal, Duration::ZERO);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            _ = session => panic!("ended"),
            () = test => {}
        }
        assert_eq!(*sent.lock().unwrap(), [7, 8, 5, 1, 7, 8, 5, 1]);
        assert_eq!(asked.load(Relaxed), 1);
    }

    #[test]
    fn test_only_who_has_neither_a_socket_nor_a_connection_is_away() {
        use std::sync::atomic::Ordering::Relaxed;
        let presence = Presence::default();
        for (alone, closing, away) in [
            (false, false, false),
            // A Wi-Fi that blinks, with the server there: as before
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            presence.alone.store(alone, Relaxed);
            presence.closing.store(closing, Relaxed);
            assert_eq!(presence.is_away(), away, "{alone} {closing}");
        }
    }

    #[test]
    fn test_keyframe_gate_opens_on_sps() {
        let mut gate = KeyframeGate::default();
        assert_eq!(
            feed(&mut gate, &[1, 1, 7, 8, 5, 1]),
            [false, false, true, true, true, true]
        );
    }

    #[test]
    fn test_keyframe_gate_idr_without_sps_stays_closed() {
        // Without the SPS/PPS headers the browser cannot decode the IDR
        let mut gate = KeyframeGate::default();
        assert_eq!(feed(&mut gate, &[5, 5]), [false, false]);
    }

    #[test]
    fn test_keyframe_gate_wait_for_keyframe_closes_again() {
        let mut gate = KeyframeGate::default();
        assert_eq!(feed(&mut gate, &[7, 1]), [true, true]);

        gate.wait_for_keyframe();

        assert_eq!(feed(&mut gate, &[1, 7, 1]), [false, true, true]);
    }

    #[test]
    fn test_keyframe_gate_idr_after_close_needs_sps() {
        // Even right after an IDR, once closed only an SPS opens the gate again
        let mut gate = KeyframeGate::default();
        assert_eq!(feed(&mut gate, &[7, 8, 5]), [true, true, true]);

        gate.wait_for_keyframe();

        assert_eq!(feed(&mut gate, &[5, 1, 7]), [false, false, true]);
    }

    #[test]
    fn test_keyframe_gate_none_is_never_sent() {
        let mut gate = KeyframeGate::default();
        assert!(!gate.should_send(None), "closed gate");

        assert!(gate.should_send(Some(7)));
        assert!(!gate.should_send(None), "open gate");
        // An empty sample does not close the gate
        assert!(gate.should_send(Some(1)));
    }

    #[test]
    fn test_keyframe_gate_starts_closed() {
        let mut gate = KeyframeGate::default();
        assert!(!gate.should_send(Some(1)));
    }

    #[tokio::test]
    async fn test_source_sends_headers_then_keyframe() {
        let (tx, mut rx) = broadcast::channel(30);

        // The crate lives in crates/streamer-client, the test video at the workspace root
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(TEST_VIDEO_PATH);
        start_test_source(tx, path.to_str().unwrap().to_owned());

        let mut types = Vec::new();
        for _ in 0..3 {
            let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("source should send a frame in time")
                .expect("channel should stay open");
            types.push(nal_type(&frame.data));
        }

        assert_eq!(types, [Some(7), Some(8), Some(5)]); // SPS, PPS, IDR
    }

    /// On virtual time: the runtime jumps to the next timer whenever every task waits, so the
    /// gap is exactly the ticker's period and does not depend on the machine's load.
    #[tokio::test(start_paused = true)]
    async fn test_source_paces_timed_frames() {
        let (tx, mut rx) = broadcast::channel(30);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(TEST_VIDEO_PATH);
        start_test_source(tx, path.to_str().unwrap().to_owned());

        // Arrival time of the next timed frame, skipping the untimed SPS/PPS
        async fn next_timed(rx: &mut broadcast::Receiver<EncodedFrame>) -> Instant {
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                    .await
                    .expect("source should send a frame in time")
                    .expect("channel should stay open");
                if frame.last_in_frame {
                    return Instant::now();
                }
            }
        }

        // The first tick of an interval completes at once, so the IDR and the first P-frame
        // leave together. The pace shows from the second timed frame to the third.
        next_timed(&mut rx).await;
        let second = next_timed(&mut rx).await;
        let third = next_timed(&mut rx).await;

        assert_eq!(third - second, H26X_FRAME_DURATION);
    }

    #[tokio::test]
    async fn test_source_pts_follow_pictures_across_the_restart() {
        // SPS, PPS, IDR, P-frame: two pictures per pass
        let path = temp_file_path("pts.h264");
        let mut stream = Vec::new();
        for nal in [[0x67, 0x42], [0x68, 0xce], [0x65, 0x88], [0x41, 0x9a]] {
            stream.extend_from_slice(&[0, 0, 0, 1]);
            stream.extend_from_slice(&nal);
        }
        std::fs::write(&path, stream).expect("should write the test stream");

        let (tx, mut rx) = broadcast::channel(30);
        start_test_source(tx, path.to_str().unwrap().to_owned());
        let mut got = Vec::new();
        for _ in 0..8 {
            let f = recv_frame(&mut rx).await.expect("channel should stay open");
            got.push((nal_type(&f.data), f.pts.as_millis(), f.last_in_frame));
        }
        let _ = std::fs::remove_file(&path);

        // SPS/PPS share the IDR's pts; the second pass goes on from picture 2
        assert_eq!(
            got,
            [
                (Some(7), 0, false),
                (Some(8), 0, false),
                (Some(5), 0, true),
                (Some(1), 33, true),
                (Some(7), 66, false),
                (Some(8), 66, false),
                (Some(5), 66, true),
                (Some(1), 99, true),
            ]
        );
    }

    /// Receives one frame, failing instead of hanging if none comes.
    async fn recv_frame(
        rx: &mut broadcast::Receiver<EncodedFrame>,
    ) -> Result<EncodedFrame, broadcast::error::RecvError> {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("source should send or close in time")
    }

    #[tokio::test]
    async fn test_source_starts_over_when_file_ends() {
        // A tiny Annex B stream: SPS, PPS, IDR, P-frame
        let path = temp_file_path("loop.h264");
        let mut stream = Vec::new();
        for nal in [[0x67, 0x42], [0x68, 0xce], [0x65, 0x88], [0x41, 0x9a]] {
            stream.extend_from_slice(&[0, 0, 0, 1]);
            stream.extend_from_slice(&nal);
        }
        std::fs::write(&path, stream).expect("should write the test stream");

        let (tx, mut rx) = broadcast::channel(30);
        start_test_source(tx, path.to_str().unwrap().to_owned());

        let mut types = Vec::new();
        for _ in 0..8 {
            let frame = recv_frame(&mut rx).await.expect("channel should stay open");
            types.push(nal_type(&frame.data));
        }
        let _ = std::fs::remove_file(&path);

        // After the last frame the file starts again with the SPS
        let pass = [Some(7), Some(8), Some(5), Some(1)];
        assert_eq!(types, [pass, pass].concat());
    }

    #[tokio::test]
    async fn test_source_stops_on_empty_file() {
        let path = temp_file_path("empty-source.h264");
        std::fs::write(&path, []).expect("should create empty file");

        let (tx, mut rx) = broadcast::channel(30);
        start_test_source(tx, path.to_str().unwrap().to_owned());

        // The task ends and drops the sender instead of restarting forever
        let result = recv_frame(&mut rx).await;
        let _ = std::fs::remove_file(&path);
        assert!(matches!(result, Err(broadcast::error::RecvError::Closed)));
    }

    #[tokio::test]
    async fn test_source_stops_on_missing_file() {
        let path = temp_file_path("missing-source.h264");

        let (tx, mut rx) = broadcast::channel(30);
        start_test_source(tx, path.to_str().unwrap().to_owned());

        let result = recv_frame(&mut rx).await;
        assert!(matches!(result, Err(broadcast::error::RecvError::Closed)));
    }

    /// A one-byte frame whose NAL type is `nal`; slices end their picture, SPS/PPS do not.
    fn frame(nal: u8, pts_ms: u64) -> EncodedFrame {
        EncodedFrame {
            data: Bytes::from(vec![nal]),
            pts: Duration::from_millis(pts_ms),
            last_in_frame: matches!(nal & 0x1f, 1 | 5),
            published: std::time::Instant::now(),
        }
    }

    #[tokio::test]
    async fn test_a_full_queue_shows_in_the_pressure_and_makes_the_encoder_skip() {
        // A session that takes 40 ms to send each frame, fed one every 10 ms: its queue grows
        // ~30 ms a frame. The pressure the encoder reads goes over 100 ms; past the queue limit
        // (300 ms without pacing) the session drops until the next SPS and the queue empties
        let pressure = QueuePressure::new();
        let slot = pressure.claim().expect("a slot");
        // A healthy session: a report just came
        slot.count_until(Some(std::time::Instant::now() + Duration::from_secs(60)));
        let (tx, rx) = broadcast::channel(64);
        let producer = async move {
            for nal in [7, 8, 5] {
                send(&tx, frame(nal, 0));
            }
            for i in 1..=30 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                send(&tx, frame(1, i * 33));
            }
            // Dropping the sender ends the session once it is through
        };
        let session = forward_frames_paced(
            rx,
            || {},
            || None,
            || false,
            Some(&slot),
            |_frame| async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                Ok::<(), ()>(())
            },
        );
        // What the encoder's thread would read before each frame, every 10 ms
        let reader = async {
            let start = std::time::Instant::now();
            let mut waits = Vec::new();
            while start.elapsed() < Duration::from_millis(900) {
                waits.push(pressure.max_wait(std::time::Instant::now()));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            waits
        };
        let ((), result, waits) = tokio::join!(producer, session, reader);
        assert_eq!(result, Ok(()));
        let max = waits.iter().max().copied().unwrap_or_default();
        assert!(max > Duration::from_millis(100), "max {max:?}");
        assert_eq!(waits.last(), Some(&Duration::ZERO), "empty at the end");

        // The encoder's pacer fed these waits, a captured frame each time: it skips over
        // 100 ms and resumes under 33 ms
        #[cfg(feature = "vaapi")]
        {
            use vaapi_encoder::{pacer::FramePacer, schedule::IdrScheduler};
            let mut pacer = FramePacer::new(
                100,
                Duration::from_secs(1),
                IdrScheduler::new(1000, Duration::from_secs(1)),
            );
            pacer.set_receivers(true);
            let mut encoded = Vec::new();
            for (i, &wait) in waits.iter().enumerate() {
                let t = Duration::from_millis(10 * i as u64 + 10);
                pacer.frame_arrived(t);
                encoded.push(pacer.poll_under(t, wait).is_some());
            }
            assert!(pacer.skipped() > 0, "{waits:?}");
            let first_skip = encoded.iter().position(|&e| !e).expect("a skip");
            assert!(waits[first_skip] > Duration::from_millis(100));
            assert!(encoded[first_skip..].contains(&true), "resumed: {waits:?}");
        }
    }

    fn send(tx: &broadcast::Sender<EncodedFrame>, frame: EncodedFrame) {
        assert!(tx.send(frame).is_ok(), "the receiver should be subscribed");
    }

    #[tokio::test]
    async fn test_forward_frames_gates_and_keeps_pts() {
        let (tx, rx) = broadcast::channel(16);
        // A P-frame before the SPS, then SPS, PPS and IDR at 33 ms, and a P-frame at 66 ms
        for f in [
            frame(0x41, 0),
            frame(0x67, 33),
            frame(0x68, 33),
            frame(0x65, 33),
            frame(0x41, 66),
        ] {
            send(&tx, f);
        }
        drop(tx);

        let mut written = Vec::new();
        let result = forward_frames(
            rx,
            || {},
            |f: EncodedFrame| {
                written.push((nal_type(&f.data), f.pts.as_millis(), f.last_in_frame));
                std::future::ready(Ok::<(), ()>(()))
            },
        )
        .await;

        assert_eq!(result, Ok(()), "a closed source ends the loop cleanly");
        assert_eq!(
            written,
            [
                (Some(7), 33, false),
                (Some(8), 33, false),
                (Some(5), 33, true),
                (Some(1), 66, true)
            ]
        );
    }

    #[tokio::test]
    async fn test_forward_frames_lag_waits_for_next_sps_and_asks_for_it() {
        let (tx, rx) = broadcast::channel(4);
        // The sink reports each write, so the test knows when the gate is open
        let (written_tx, mut written_rx) = tokio::sync::mpsc::unbounded_channel();
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let request = move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };
        let task = tokio::spawn(forward_frames(rx, request, move |f: EncodedFrame| {
            let _ = written_tx.send(nal_type(&f.data));
            std::future::ready(Ok::<(), ()>(()))
        }));

        send(&tx, frame(0x67, 0));
        send(&tx, frame(0x41, 0));
        assert_eq!(written_rx.recv().await, Some(Some(7)));
        assert_eq!(written_rx.recv().await, Some(Some(1)));

        // Six P-frames and then SPS + P-frame into a channel of four: the receiver lags and
        // finds 1, 1, 7, 1. The two P-frames that survived the lag must not be written.
        for i in 1..=6 {
            send(&tx, frame(0x41, 33 * i));
        }
        send(&tx, frame(0x67, 231));
        send(&tx, frame(0x41, 231));
        drop(tx);

        assert_eq!(task.await.expect("task should not panic"), Ok(()));
        let mut after_lag = Vec::new();
        while let Some(nal) = written_rx.recv().await {
            after_lag.push(nal);
        }
        assert_eq!(after_lag, [Some(7), Some(1)]);
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the lag asks for a keyframe once"
        );
    }

    #[test]
    fn test_lag_requests_at_most_one_per_second() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut lag = LagRequests::default();
        assert!(!lag.poll(t0), "nothing to ask before a lag");
        assert!(lag.lagged(t0), "the first lag asks at once");
        assert!(!lag.poll(t0 + ms(10)), "one request per lag");

        // A second lag inside the second waits for its end, then asks once
        assert!(!lag.lagged(t0 + ms(500)));
        assert!(!lag.poll(t0 + ms(999)));
        assert!(lag.poll(t0 + ms(1000)));
        assert!(!lag.poll(t0 + ms(1100)));

        // A lag after the second asks at once
        assert!(lag.lagged(t0 + ms(2500)));
    }

    #[test]
    fn test_lag_request_waiting_is_dropped_when_an_sps_arrives() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut lag = LagRequests::default();
        assert!(lag.lagged(t0));
        assert!(!lag.lagged(t0 + ms(300)));
        // The periodic IDR (or the one asked for) arrives first: the picture recovers
        lag.keyframe_arrived();
        assert!(!lag.poll(t0 + ms(1500)));
    }

    /// `frame` as if the source had published it `ms` milliseconds ago.
    fn published_ago(mut frame: EncodedFrame, ms: u64) -> EncodedFrame {
        frame.published = std::time::Instant::now()
            .checked_sub(Duration::from_millis(ms))
            .expect("the clock is far enough from its origin");
        frame
    }

    /// A keyframe of 125 KB (SPS, PPS, IDR slice), then a P-frame that waited `p_wait_ms`:
    /// what reaches the sink, and the keyframe requests, with `pacing`.
    async fn after_a_big_keyframe(
        pacing: Option<Pacing>,
        p_wait_ms: u64,
    ) -> (Vec<Option<u8>>, usize) {
        let (tx, rx) = broadcast::channel(16);
        let mut idr = frame(0x65, 33);
        idr.data = Bytes::from([vec![0x65], vec![0u8; 125_000]].concat());
        for f in [
            frame(0x67, 33),
            frame(0x68, 33),
            idr,
            published_ago(frame(0x41, 66), p_wait_ms),
        ] {
            send(&tx, f);
        }
        drop(tx);
        let mut requests = 0;
        let mut written = Vec::new();
        let result = forward_frames_paced(
            rx,
            || requests += 1,
            move || pacing,
            || false,
            None,
            |f: EncodedFrame| {
                written.push(nal_type(&f.data));
                std::future::ready(Ok::<(), ()>(()))
            },
        )
        .await;
        assert_eq!(result, Ok(()));
        (written, requests)
    }

    #[test]
    fn test_a_rate_change_reaches_every_sessions_pacing() {
        let (frames, _) = broadcast::channel(1);
        let source = FrameSource::new(frames, None, 0x28).with_pacing(Some(4_000_000), 30, 2.0);
        let mut first = source.pacing().expect("paced");
        let mut second = source.clone().pacing().expect("paced");
        assert_eq!(*first.borrow(), Pacing::for_stream(4_000_000, 30, 2.0));
        source.rate_changed(1_500_000, true);
        for rx in [&mut first, &mut second] {
            assert!(rx.has_changed().expect("open"));
            assert_eq!(
                *rx.borrow_and_update(),
                Pacing::for_stream(1_500_000, 30, 2.0)
            );
        }
        // Without pacing (CQP, the file): nothing to follow
        let (frames, _) = broadcast::channel(1);
        let unpaced = FrameSource::new(frames, None, 0x28).with_pacing(None, 30, 2.0);
        assert!(unpaced.pacing().is_none());
        unpaced.rate_changed(1_500_000, true);
    }

    #[tokio::test]
    async fn test_the_frames_after_a_big_idr_get_its_time_through_the_pacer() {
        // 1.5 Mbit/s, factor 2 (keyframes at the 3 x boost): the 125 KB keyframe takes ~206 ms
        // through the bucket, so the limit is ~506 ms. A P-frame that waited 450 ms behind it
        // is on time
        let pacing = Pacing::for_stream(1_500_000, 30, 2.0);
        let (written, requests) = after_a_big_keyframe(Some(pacing), 450).await;
        assert_eq!(written, [Some(7), Some(8), Some(5), Some(1)]);
        assert_eq!(requests, 0, "no keyframe asked for: no PLI cycle");
        // Without pacing the limit is 300 ms: the same wait drops it and asks for a keyframe
        let (written, requests) = after_a_big_keyframe(None, 450).await;
        assert_eq!(written, [Some(7), Some(8), Some(5)]);
        assert_eq!(requests, 1);
    }

    #[tokio::test]
    async fn test_a_keyframes_own_nals_are_never_dropped_for_waiting() {
        let (tx, rx) = broadcast::channel(16);
        for f in [
            frame(0x67, 0),
            frame(0x68, 0),
            frame(0x65, 0),
            // A whole keyframe that waited 2 s (the limit is at most 1 s): still sent
            published_ago(frame(0x67, 33), 2_000),
            published_ago(frame(0x68, 33), 2_000),
            published_ago(frame(0x65, 33), 2_000),
        ] {
            send(&tx, f);
        }
        drop(tx);
        let mut written = Vec::new();
        let result = forward_frames(
            rx,
            || {},
            |f: EncodedFrame| {
                written.push(nal_type(&f.data));
                std::future::ready(Ok::<(), ()>(()))
            },
        )
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(
            written,
            [Some(7), Some(8), Some(5), Some(7), Some(8), Some(5)]
        );
    }

    #[tokio::test]
    async fn test_forward_frames_drops_late_nals_until_the_next_sps() {
        let (tx, rx) = broadcast::channel(16);
        for f in [
            frame(0x67, 0),
            frame(0x41, 33),
            // Waited longer than the queue limit (300 ms without pacing): dropped, the gate
            // closes, an IDR is asked for
            published_ago(frame(0x41, 66), 400),
            frame(0x41, 100),
            // A late SPS still opens the gate: it starts a new GOP
            published_ago(frame(0x67, 133), 400),
            frame(0x65, 133),
            // Late, but the request limit (1 s) defers the new request
            published_ago(frame(0x41, 166), 400),
            frame(0x41, 200),
        ] {
            send(&tx, f);
        }
        drop(tx);

        let mut requests = 0;
        let mut written = Vec::new();
        let result = forward_frames(
            rx,
            || requests += 1,
            |f: EncodedFrame| {
                written.push((nal_type(&f.data), f.pts.as_millis()));
                std::future::ready(Ok::<(), ()>(()))
            },
        )
        .await;

        assert_eq!(result, Ok(()));
        assert_eq!(
            written,
            [(Some(7), 0), (Some(1), 33), (Some(7), 133), (Some(5), 133)]
        );
        assert_eq!(requests, 1);
    }

    #[test]
    fn test_gate_reports_whether_it_is_open() {
        let mut gate = KeyframeGate::default();
        assert!(!gate.is_open());
        gate.should_send(Some(7));
        assert!(gate.is_open());
        gate.wait_for_keyframe();
        assert!(!gate.is_open());
    }

    /// Writes frames; the third write fails with `error`, as webrtc's does once the
    /// connection's driver is gone. `closing`: whether the session was marked closing first.
    async fn send_until_failure(
        closing: bool,
        error: webrtc::error::Error,
    ) -> (Result<(), SinkError>, usize) {
        let (tx, rx) = broadcast::channel(16);
        for f in [
            frame(0x67, 0),
            frame(0x65, 0),
            frame(0x41, 33),
            frame(0x41, 66),
        ] {
            send(&tx, f);
        }
        drop(tx);
        let flag: Closing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let error = std::sync::Mutex::new(Some(error));
        let mut writes = 0;
        let result = forward_frames(
            rx,
            || {},
            |_f: EncodedFrame| {
                writes += 1;
                let outcome = if writes == 3 {
                    // The viewer leaves: main marks the session, then closes the connection
                    if closing {
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    let e = error.lock().unwrap().take().unwrap();
                    Err(write_error(&flag, &e))
                } else {
                    Ok(())
                };
                std::future::ready(outcome)
            },
        )
        .await;
        (result, writes)
    }

    /// webrtc's error for a write to a stopped connection: the send error's Debug, with the
    /// packet in it
    fn driver_stopped() -> webrtc::error::Error {
        webrtc::error::Error::Other(
            "SendError { .. SenderRtp(RtpSenderId(1), Packet { payload: b\"SECRET-PAYLOAD\" }) }"
                .to_owned(),
        )
    }

    #[tokio::test]
    async fn test_a_session_that_closes_while_sending_ends_without_an_error() {
        let (result, writes) = send_until_failure(true, driver_stopped()).await;
        assert_eq!(result, Err(SinkError::Closed));
        assert_eq!(writes, 3, "the loop ends at the failed write");
        assert_eq!(
            end_message("video", &result).as_deref(),
            Some("video: viewer left")
        );
        // A closed track fails the same way
        let unbound = webrtc::error::Error::Other("track is not binding yet".to_owned());
        assert_eq!(
            send_until_failure(true, unbound).await.0,
            Err(SinkError::Closed)
        );
    }

    #[tokio::test]
    async fn test_a_write_error_while_open_is_reported_without_its_text() {
        let (result, writes) = send_until_failure(false, driver_stopped()).await;
        assert_eq!(writes, 3, "the loop still ends at the first error");
        let line = end_message("video", &result).unwrap();
        assert_eq!(
            line,
            "Error sending video: RTP write: connection driver stopped"
        );
        assert!(!line.contains("SECRET-PAYLOAD"));

        let (result, _) = send_until_failure(false, webrtc::error::Error::ErrBindFailed).await;
        assert_eq!(
            end_message("video", &result).as_deref(),
            Some("Error sending video: RTP write: webrtc error ErrBindFailed")
        );
        assert_eq!(end_message("video", &Ok(())), None);
    }

    #[tokio::test]
    async fn test_forward_frames_stops_on_sink_error() {
        let (tx, rx) = broadcast::channel(16);
        send(&tx, frame(0x67, 0));
        send(&tx, frame(0x68, 0));

        let mut calls = 0;
        let result = forward_frames(
            rx,
            || {},
            |_f: EncodedFrame| {
                calls += 1;
                std::future::ready(Err::<(), _>("write failed"))
            },
        )
        .await;

        assert_eq!(result, Err("write failed"));
        assert_eq!(calls, 1, "nothing is written after the first failure");
        drop(tx);
    }

    #[test]
    fn test_viewer_joining_warms_up_only_without_receivers() {
        let (frames, _) = broadcast::channel::<EncodedFrame>(1);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let source = FrameSource::new(frames, None, TEST_VIDEO_H264_LEVEL).with_warm_up(Arc::new(
            move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            },
        ));
        let count = || calls.load(std::sync::atomic::Ordering::Relaxed);

        source.viewer_joining();
        assert_eq!(count(), 1, "nobody receives: warm up");

        let first = source.subscribe();
        source.viewer_joining();
        assert_eq!(count(), 1, "a session receives: the encoder is busy");

        drop(first);
        source.clone().viewer_joining();
        assert_eq!(count(), 2, "the last session left: idle again");
    }

    #[test]
    fn test_viewer_joining_without_warm_up_does_nothing() {
        let (frames, _) = broadcast::channel::<EncodedFrame>(1);
        // The file and VA-API test sources: nothing to warm up, nothing to fail
        FrameSource::new(frames, None, TEST_VIDEO_H264_LEVEL).viewer_joining();
    }

    #[test]
    fn test_frame_source_forwards_keyframe_requests() {
        let (frames, _) = broadcast::channel(1);
        let (keyframe_tx, keyframe_rx) = std::sync::mpsc::channel();
        let source = FrameSource::new(frames, Some(keyframe_tx), TEST_VIDEO_H264_LEVEL);

        source
            .clone()
            .keyframe_requester()
            .request(KeyframeReason::Join);
        source.keyframe_requester().request(KeyframeReason::Viewer);

        assert_eq!(
            keyframe_rx.try_iter().collect::<Vec<_>>(),
            [KeyframeReason::Join, KeyframeReason::Viewer]
        );
    }

    #[test]
    fn test_frame_source_without_encoder_ignores_requests() {
        let (frames, _) = broadcast::channel(1);
        // The file source: nothing to ask, nothing to fail
        FrameSource::new(frames.clone(), None, TEST_VIDEO_H264_LEVEL)
            .keyframe_requester()
            .request(KeyframeReason::Viewer);

        // An encoder thread that is gone: the request is dropped, not a panic
        let (keyframe_tx, keyframe_rx) = std::sync::mpsc::channel();
        drop(keyframe_rx);
        FrameSource::new(frames, Some(keyframe_tx), TEST_VIDEO_H264_LEVEL)
            .keyframe_requester()
            .request(KeyframeReason::Viewer);
    }

    #[test]
    fn test_frame_source_calls_the_given_requester() {
        let (frames, _) = broadcast::channel(1);
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let request: RequestKeyframe = Arc::new(move |_reason| {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        let source = FrameSource::with_requester(frames, Some(request), 0x28);
        source.keyframe_requester().request(KeyframeReason::Lag);
        source
            .clone()
            .keyframe_requester()
            .request(KeyframeReason::Lag);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn test_gop_frames_stays_within_the_7_bit_frame_num() {
        assert_eq!(gop_frames(2, 30), Ok(60));
        assert_eq!(gop_frames(4, 30), Ok(120));
        let too_long = gop_frames(5, 30).unwrap_err();
        assert!(
            too_long.contains("150") && too_long.contains("128"),
            "{too_long}"
        );
        assert!(gop_frames(0, 30).is_err());
        assert!(gop_frames(u32::MAX, 30).is_err(), "no overflow");
    }

    #[tokio::test]
    async fn test_frame_source_subscribers_get_the_frames() {
        let (frames, _) = broadcast::channel(4);
        let source = FrameSource::new(frames.clone(), None, TEST_VIDEO_H264_LEVEL);
        let mut rx = source.subscribe();

        send(&frames, frame(0x67, 0));

        let received = recv_frame(&mut rx).await.expect("channel should stay open");
        assert_eq!(nal_type(&received.data), Some(7));
    }

    /// Another encoder behind the same source: what the sessions and the controller hold reaches it.
    #[test]
    fn test_another_encoder_takes_the_place_of_the_one_before() {
        type Heard = Arc<std::sync::Mutex<Vec<String>>>;
        let heard = Heard::default();
        let encoder = |name: &'static str| {
            let (asked, told, warmed) = (heard.clone(), heard.clone(), heard.clone());
            let say = move |heard: &Heard, what: String| {
                heard.lock().unwrap().push(format!("{name} {what}"));
            };
            let request: RequestKeyframe =
                Arc::new(move |reason| say(&asked, format!("{reason:?}")));
            let (frames, _) = broadcast::channel(4);
            FrameSource::with_requester(frames, Some(request), 40)
                .with_pacing(Some(6_000_000), 30, 1.3)
                .with_rate_setter(RateSetter {
                    ceiling_bps: 6_000_000,
                    set: Arc::new(move |bps| say(&told, bps.to_string())),
                })
                .with_warm_up(Arc::new(move || say(&warmed, "warm".to_owned())))
        };
        let source = encoder("old");
        let (requester, setter) = (source.keyframe_requester(), source.rate_setter().unwrap());
        requester.request(KeyframeReason::Join);
        source.rate_changed(2_000_000, true);
        (setter.set)(2_000_000);
        source.unplug();
        // Between the two: a keyframe waits, and the last rate counts
        requester.request(KeyframeReason::Viewer);
        source.rate_changed(1_500_000, true);
        (setter.set)(1_500_000);
        assert_eq!(source.outlet().rate_bps, Some(1_500_000));
        source.plug_in(&encoder("new"));
        requester.request(KeyframeReason::Lag);
        (setter.set)(1_800_000);
        source.viewer_joining();
        assert_eq!(
            *heard.lock().unwrap(),
            [
                "old Join",
                "old 2000000",
                "new 1500000",
                "new Viewer",
                "new Lag",
                "new 1800000",
                "new warm"
            ]
        );
    }
}
