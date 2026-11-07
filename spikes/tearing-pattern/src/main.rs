//! Tearing test pattern generator: a native Wayland client (wl_shm) that, on every frame
//! callback, draws frame counter N with `screen_capture::pattern` (three barcode bands and a
//! per-row strip, every pixel rewritten, whole-buffer damage), checks its own buffer (every row
//! of the three bands and of the strip must read N; any failure stops it with an error), and
//! logs `n,commit_ns,width,height,generation` (CLOCK_MONOTONIC, taken just before
//! wl_surface.commit) to a CSV file. The 8-bit geometry generation goes up whenever a frame of a new size is drawn, and
//! is drawn into the bands, so a checker relocates instead of mistaking a resize for tearing.
//!
//! cargo run --release --manifest-path spikes/tearing-pattern/Cargo.toml -- \
//!     --log /path/outside/git/pattern.csv [--window] [--seconds N]
//!
//! Fullscreen by default; `--window` opens a maximized window (the pattern needs at least
//! 1824x320 px). Shows only grey, black and white blocks; the low bits of N flip every frame,
//! so some small blocks flicker.

use screen_capture::pattern::{self, Layout};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use std::{
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
};

const DEFAULT_SIZE: (u32, u32) = (1920, 1080);

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write into
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec.max(0) as u64 * 1_000_000_000 + ts.tv_nsec.max(0) as u64
}

struct Args {
    log: PathBuf,
    window: bool,
    seconds: u64,
}

fn parse_args() -> Result<Args, String> {
    let mut log = None;
    let (mut window, mut seconds) = (false, 120);
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--log" => log = Some(PathBuf::from(it.next().ok_or("--log needs a file path")?)),
            "--window" => window = true,
            "--seconds" => {
                seconds = it
                    .next()
                    .and_then(|s| s.parse().ok())
                    .filter(|&s| s > 0)
                    .ok_or("--seconds needs a positive number")?;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(Args {
        log: log.ok_or("--log FILE is required")?,
        window,
        seconds,
    })
}

struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    pool: SlotPool,
    window: Window,
    buffer: Option<Buffer>,
    width: u32,
    height: u32,
    layout: Option<Layout>,
    /// Goes up whenever a frame of a new size is drawn (not on every configure: a drag sends
    /// several per frame); drawn into the bands
    generation: u8,
    /// Size of the last frame drawn
    drawn: Option<(u32, u32)>,
    configured: bool,
    n: u32,
    log: BufWriter<File>,
    exit: bool,
    error: Option<String>,
}

impl App {
    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let (width, height) = (self.width, self.height);
        let Some(layout) = self.layout else {
            let (min_w, min_h) = Layout::min_size();
            self.fail(format!(
                "a {width}x{height} window is too small for the pattern (needs {min_w}x{min_h})"
            ));
            return;
        };
        if self.drawn.is_some_and(|size| size != (width, height)) {
            self.generation = self.generation.wrapping_add(1);
            eprintln!(
                "pattern: {width}x{height}, generation {} (from frame {})",
                self.generation, self.n
            );
        }
        self.drawn = Some((width, height));
        let stride = width as i32 * 4;
        let pool = &mut self.pool;
        let buffer = match self.buffer.take() {
            Some(buffer) => buffer,
            None => match pool.create_buffer(
                width as i32,
                height as i32,
                stride,
                wl_shm::Format::Xrgb8888,
            ) {
                Ok((buffer, _)) => buffer,
                Err(e) => return self.fail(format!("creating a shm buffer: {e}")),
            },
        };
        // The compositor may still hold the last buffer: then draw into a second one
        let (buffer, canvas) = match pool.canvas(&buffer) {
            Some(_) => {
                let canvas = pool.canvas(&buffer).expect("checked just above");
                (buffer, canvas)
            }
            None => match pool.create_buffer(
                width as i32,
                height as i32,
                stride,
                wl_shm::Format::Xrgb8888,
            ) {
                Ok((second, canvas)) => (second, canvas),
                Err(e) => return self.fail(format!("creating a shm buffer: {e}")),
            },
        };
        pattern::draw(
            canvas,
            stride as usize,
            width,
            height,
            &layout,
            self.n,
            self.generation,
        );
        // Self-check: what is about to be committed must read as frame n everywhere
        let luma = |x: u32, y: u32| {
            (x < width && y < height)
                .then(|| canvas.get((y * width + x) as usize * 4 + 1).copied())
                .flatten()
        };
        if let Err(e) = pattern::verify_drawn(&luma, &layout, self.n, self.generation) {
            return self.fail(format!("self-check of frame {} failed: {e}", self.n));
        }

        let surface = self.window.wl_surface();
        surface.damage_buffer(0, 0, width as i32, height as i32);
        surface.frame(qh, FrameCallbackData(surface.clone()));
        if let Err(e) = buffer.attach_to(surface) {
            return self.fail(format!("attaching the buffer: {e}"));
        }
        let commit_ns = monotonic_ns();
        self.window.commit();
        let line = format!(
            "{},{commit_ns},{width},{height},{}",
            self.n, self.generation
        );
        if let Err(e) = writeln!(self.log, "{line}").and_then(|()| self.log.flush()) {
            return self.fail(format!("writing the log: {e}"));
        }
        self.buffer = Some(buffer);
        self.n = self.n.wrapping_add(1);
    }

    fn fail(&mut self, message: String) {
        self.error.get_or_insert(message);
        self.exit = true;
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.draw(qh);
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        let width = configure.new_size.0.map_or(DEFAULT_SIZE.0, |v| v.get());
        let height = configure.new_size.1.map_or(DEFAULT_SIZE.1, |v| v.get());
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.layout = Layout::for_size(width, height);
            // A buffer of the old size cannot be reused
            self.buffer = None;
            eprintln!("pattern: configured {width}x{height}");
        }
        if !self.configured {
            // Frame callbacks drive every later frame
            self.configured = true;
            self.draw(qh);
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(App);

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

smithay_client_toolkit::delegate_dispatch2!(App);

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&args.log)
        .map_err(|e| format!("{}: {e}", args.log.display()))?;
    let mut log = BufWriter::new(file);
    writeln!(log, "n,commit_ns,width,height,generation").map_err(|e| e.to_string())?;

    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland: {e}"))?;
    let (globals, mut queue) = registry_queue_init(&conn).map_err(|e| format!("registry: {e}"))?;
    let qh = queue.handle();
    let compositor =
        CompositorState::bind(&globals, &qh).map_err(|e| format!("wl_compositor: {e}"))?;
    let xdg_shell = XdgShell::bind(&globals, &qh).map_err(|e| format!("xdg_wm_base: {e}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm: {e}"))?;

    let surface = compositor.create_surface(&qh);
    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title("Tearing test pattern");
    window.set_app_id("screen-sharing.tearing-pattern");
    if args.window {
        window.set_maximized();
    } else {
        window.set_fullscreen(None);
    }
    window.commit();

    let (w, h) = DEFAULT_SIZE;
    let pool =
        SlotPool::new((w * h * 4 * 2) as usize, &shm).map_err(|e| format!("shm pool: {e}"))?;
    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        window,
        buffer: None,
        width: 0,
        height: 0,
        layout: None,
        generation: 0,
        drawn: None,
        configured: false,
        n: 0,
        log,
        exit: false,
        error: None,
    };

    let end = Instant::now() + Duration::from_secs(args.seconds);
    while !app.exit && Instant::now() < end {
        queue
            .blocking_dispatch(&mut app)
            .map_err(|e| format!("Wayland dispatch: {e}"))?;
    }
    eprintln!("pattern: {} frames drawn", app.n);
    app.error.map_or(Ok(()), Err)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tearing-pattern: {e}");
            ExitCode::FAILURE
        }
    }
}
