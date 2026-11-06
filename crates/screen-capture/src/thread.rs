//! The capture thread: owns the PipeWire main loop and every VA object (they are `Rc`, not
//! `Send`), negotiates a BGRx DMA-BUF LINEAR stream from the portal's node, and for each frame
//! imports its buffer (once per PipeWire buffer, see [`SurfaceCache`]) and converts it with the
//! VPP into the "last frame" NV12 surface. No encoding yet (3b).
//!
//! Commands from other threads (stop, portal closed) arrive through a `pipewire::channel`; a
//! loop timer prints statistics every second and takes the `--dump-frame` picture.

use crate::{
    dump,
    shutdown::{Shutdown, StopReason, StreamState},
    surfaces::SurfaceCache,
};
use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFlags, VideoFormat, VideoInfoRaw},
        },
        pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value, serialize::PodSerializer},
        utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle, SpaTypes},
    },
};
use std::{
    cell::RefCell,
    io::{self, Cursor},
    os::fd::{BorrowedFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vaapi_encoder::{
    libva::{self, Display, Image, Surface, UsageHint, VAImageFormat},
    vpp::{self, DRM_FORMAT_MOD_LINEAR, DmaBufLayout, DmaBufXrgb, Vpp},
};

const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// The dump waits this long after the first frame, so the portal dialog is gone
const DUMP_AFTER: Duration = Duration::from_secs(2);

pub enum Command {
    /// The app stops the capture (quitting, Ctrl+C)
    Stop,
    /// The portal closed the session: the user stopped sharing
    PortalClosed,
}

/// Sends commands to the capture thread.
pub struct CaptureControl(pw::channel::Sender<Command>);

impl CaptureControl {
    pub fn stop(&self) {
        // Fails only if the thread already ended, which is what was asked
        let _ = self.0.send(Command::Stop);
    }

    pub fn portal_closed(&self) {
        let _ = self.0.send(Command::PortalClosed);
    }
}

pub struct CaptureOptions {
    /// Write one converted frame as PNG to this new file (checked with
    /// [`dump::check_dump_path`] beforehand)
    pub dump_frame: Option<PathBuf>,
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

/// The modifier we offer: LINEAR as a choice for the compositor to accept (DONT_FIXATE), or
/// fixed after the compositor asked for fixation.
#[derive(Clone, Copy)]
enum ModifierOffer {
    Choice,
    Fixed,
}

/// BGRx DMA-BUF with the LINEAR modifier, any size and rate (no shared-memory fallback).
fn enum_format(modifier: ModifierOffer) -> Vec<u8> {
    let mut object = spa::pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    let linear = DRM_FORMAT_MOD_LINEAR as i64;
    object.properties.push(match modifier {
        ModifierOffer::Choice => Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: linear,
                    alternatives: vec![linear],
                },
            ))),
        },
        ModifierOffer::Fixed => Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(linear),
        },
    });
    serialize(object)
}

/// Buffers must be DMA-BUFs.
fn buffers_param() -> Vec<u8> {
    serialize(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property {
            key: spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: PropertyFlags::empty(),
            value: Value::Int(1 << spa::sys::SPA_DATA_DmaBuf),
        }],
    })
}

fn serialize(object: Object) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .expect("serializing a pod built here cannot fail")
        .0
        .into_inner()
}

fn pods(bytes: &[Vec<u8>]) -> Vec<&Pod> {
    bytes
        .iter()
        .map(|b| Pod::from_bytes(b).expect("bytes come from PodSerializer"))
        .collect()
}

/// The negotiated picture: its VPP and the NV12 surface holding the last frame.
struct Picture {
    width: u32,
    height: u32,
    vpp: Vpp,
    last_frame: Surface<()>,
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
}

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
    dump: Option<PathBuf>,
}

/// What a dequeued buffer holds.
enum Incoming {
    Frame {
        fd: RawFd,
        stride: u32,
        offset: u32,
        maxsize: u32,
        empty: bool,
    },
    Corrupted,
}

/// Reads the first (only) data plane of a dequeued buffer, checking everything PipeWire hands
/// over before using it.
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
    Ok(Incoming::Frame {
        fd,
        stride,
        offset: chunk.offset,
        maxsize: data.maxsize,
        empty: chunk.size == 0,
    })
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
    /// A (new) format was negotiated: new VPP and last-frame surface; every imported surface
    /// belongs to the old buffers. Whether anything changed.
    fn configure(&mut self, width: u32, height: u32) -> Result<bool, String> {
        if self
            .picture
            .as_ref()
            .is_some_and(|p| (p.width, p.height) == (width, height))
        {
            // The same format again (PipeWire repeats it after fixation): keep everything;
            // buffers that change come through remove_buffer, or with a new layout
            return Ok(false);
        }
        self.cache.clear();
        self.picture = None;
        let vpp = Vpp::new(&self.display, width, height).map_err(|e| e.to_string())?;
        let last_frame = self
            .display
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
            .ok_or("vaCreateSurfaces returned no surface")?;
        self.picture = Some(Picture {
            width,
            height,
            vpp,
            last_frame,
        });
        Ok(true)
    }

    /// Imports (or reuses) the buffer's surface and converts it into the last frame.
    ///
    /// # Safety
    /// As [`read_buffer`].
    unsafe fn convert(&mut self, buffer: *mut pw::sys::pw_buffer) -> Result<(), String> {
        let State {
            display,
            picture,
            cache,
            stats,
            ..
        } = self;
        let Some(picture) = picture else {
            return Ok(()); // no format yet
        };
        let (fd, stride, offset, maxsize, empty) = match unsafe { read_buffer(buffer) }? {
            Incoming::Corrupted => {
                stats.corrupted += 1;
                return Ok(());
            }
            Incoming::Frame {
                fd,
                stride,
                offset,
                maxsize,
                empty,
            } => (fd, stride, offset, maxsize, empty),
        };
        stats.empty += u64::from(empty);
        // Some producers leave maxsize at 0 for DMA-BUFs: then the picture's own extent
        let size = if maxsize > 0 {
            maxsize
        } else {
            offset.saturating_add(stride.saturating_mul(picture.height))
        };
        let layout = DmaBufLayout {
            width: picture.width,
            height: picture.height,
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
            .convert(surface, &picture.last_frame)
            .map_err(|e| e.to_string())?;
        let vpp_time = start.elapsed();

        stats.first_frame.get_or_insert(start);
        stats.frames += 1;
        stats.vpp_total += vpp_time;
        stats.window_frames += 1;
        stats.window_vpp += vpp_time;
        stats.window_vpp_max = stats.window_vpp_max.max(vpp_time);
        Ok(())
    }

    /// One line of statistics for the last interval; resets the interval.
    fn report(&mut self) {
        let now = Instant::now();
        let window = self.stats.window_start.replace(now).map(|t| now - t);
        let s = &mut self.stats;
        let Some(window) = window else {
            // First tick: only starts the interval (frames before it are not in any line)
            s.window_frames = 0;
            s.window_vpp = Duration::ZERO;
            s.window_vpp_max = Duration::ZERO;
            return;
        };
        let fps = f64::from(s.window_frames) / window.as_secs_f64();
        let vpp_avg = if s.window_frames > 0 {
            ms(s.window_vpp) / f64::from(s.window_frames)
        } else {
            0.0
        };
        eprintln!(
            "capture: {fps:5.1} fps | VPP avg {vpp_avg:.2} ms, max {:.2} ms | cache {} hits, {} \
             misses, {} surfaces, {} buffers added | superseded {}, empty {}, corrupted {}",
            ms(s.window_vpp_max),
            self.cache.hits(),
            self.cache.misses(),
            self.cache.len(),
            self.buffers_added,
            s.superseded,
            s.empty,
            s.corrupted
        );
        s.window_frames = 0;
        s.window_vpp = Duration::ZERO;
        s.window_vpp_max = Duration::ZERO;
    }

    /// Writes the last frame as PNG once, when it is due.
    fn dump_if_due(&mut self) {
        let due = self
            .stats
            .first_frame
            .is_some_and(|t| t.elapsed() >= DUMP_AFTER);
        if !due {
            return;
        }
        let Some(path) = self.dump.take() else { return };
        match self.dump_to(&path) {
            Ok(()) => eprintln!("capture: last frame written to {}", path.display()),
            Err(e) => eprintln!("capture: could not dump the frame: {e}"),
        }
    }

    fn dump_to(&self, path: &Path) -> Result<(), String> {
        let picture = self.picture.as_ref().ok_or("no picture yet")?;
        let (w, h) = (picture.width, picture.height);
        let image = Image::create_from(&picture.last_frame, self.nv12, (w, h), (w, h))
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
        let png = dump::encode_png(w, h, &rgb).ok_or("PNG encoding failed")?;
        dump::write_new(path, &png).map_err(|e| format!("{}: {e}", path.display()))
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
            "capture: total {} frames in {:.1} s, VPP avg {vpp_avg:.2} ms | cache {} hits, {} \
             misses | superseded {}, empty {}, corrupted {}",
            s.frames,
            elapsed.as_secs_f64(),
            self.cache.hits(),
            self.cache.misses(),
            s.superseded,
            s.empty,
            s.corrupted
        );
    }
}

/// Records why to stop; quits the loop for the first reason.
fn stop(state: &mut State, mainloop: &pw::main_loop::MainLoopRc, reason: StopReason) {
    if state.shutdown.stop(reason) {
        mainloop.quit();
    }
}

/// Checks the negotiated format; returns the params to send next (fixation or buffers).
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
        return Ok(vec![enum_format(ModifierOffer::Fixed)]);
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
    if state.configure(width, height)? {
        let rate = info.framerate();
        eprintln!(
            "capture: negotiated {width}x{height} BGRx DMA-BUF LINEAR, framerate {}/{}",
            rate.num, rate.denom
        );
    }
    Ok(vec![buffers_param()])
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

    let display = Display::open()
        .ok_or_else(|| StopReason::Failed("could not open a VA-API display".to_owned()))?;
    let nv12 = display
        .query_image_formats()
        .map_err(|e| failed("vaQueryImageFormats", &format!("{e:?}")))?
        .into_iter()
        .find(|f| f.fourcc == libva::VA_FOURCC_NV12)
        .ok_or_else(|| StopReason::Failed("the driver has no NV12 image format".to_owned()))?;
    let state = Rc::new(RefCell::new(State {
        display,
        nv12,
        shutdown: Shutdown::new(),
        picture: None,
        cache: SurfaceCache::new(),
        buffers_added: 0,
        stats: Stats::default(),
        dump: options.dump_frame,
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
            let (state, mainloop) = (Rc::clone(&state), mainloop.clone());
            move |_, _, old, new| {
                eprintln!("capture: stream {old:?} -> {new:?}");
                if state.borrow_mut().shutdown.on_stream_state(&mirror(&new)) {
                    mainloop.quit();
                }
            }
        })
        .param_changed({
            let (state, mainloop) = (Rc::clone(&state), mainloop.clone());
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
                        Err(e) => return stop(&mut st, &mainloop, StopReason::Failed(e)),
                    }
                };
                if let Err(e) = stream.update_params(&mut pods(&params)) {
                    let reason = StopReason::Failed(format!("PipeWire update_params: {e}"));
                    stop(&mut state.borrow_mut(), &mainloop, reason);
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
            let (state, mainloop) = (Rc::clone(&state), mainloop.clone());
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
                    // SAFETY: `newest` is dequeued and only queued back after this
                    if let Err(e) = unsafe { st.convert(newest) } {
                        stop(&mut st, &mainloop, StopReason::Failed(e));
                    }
                }
                // The VPP has synced: the GPU is done reading, the compositor may reuse it
                unsafe { stream.queue_raw_buffer(newest) };
            }
        })
        .register()
        .map_err(|e| failed("PipeWire listener", &e))?;

    let _commands = commands.attach(mainloop.loop_(), {
        let (state, mainloop) = (Rc::clone(&state), mainloop.clone());
        move |command| {
            let mut st = state.borrow_mut();
            let first = match command {
                Command::Stop => st.shutdown.stop(StopReason::Requested),
                Command::PortalClosed => st.shutdown.on_portal_closed(),
            };
            if first {
                mainloop.quit();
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
        .update_timer(Some(STATS_INTERVAL), Some(STATS_INTERVAL))
        .into_sync_result()
        .map_err(|e| failed("PipeWire timer", &e))?;

    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT,
            &mut pods(&[enum_format(ModifierOffer::Choice)]),
        )
        .map_err(|e| failed("PipeWire stream connect", &e))?;

    // A reason recorded during setup already asked the loop to quit; running it would block
    if state.borrow().shutdown.reason().is_none() {
        mainloop.run();
    }

    // Disconnecting fires remove_buffer for every buffer: their surfaces drop here
    let _ = stream.disconnect();
    drop(timer);
    drop(listener);
    let mut st = state.borrow_mut();
    st.print_totals();
    std::mem::take(&mut st.shutdown).into_outcome()
}
