//! `--source screen` (feature `screen`): the screen through the ScreenCast portal, captured and
//! encoded on a dedicated thread (crates/screen-capture), with the same structure as the VA-API
//! test source, and scaled down to what the [`Mode`] sends:
//! - the capture thread publishes each NAL on the shared broadcast;
//! - it idles while no session is subscribed (`receiver_count() == 0`);
//! - IDRs on request (subscribe, PLI/FIR) go through its PipeWire channel, at most one per second.
//!
//! If the share ends outside the app (KDE's indicator, the portal), [`EncoderThread::ended`]
//! resolves with an error and the program exits with it.

use crate::encoder_slot::{EncoderPermit, EncoderSlot, EncoderThread, Joiner};
use crate::mode::Mode;
use crate::panel::{Phase, SharedPanel, Step};
use crate::transmission::{Chosen, Dialog, Held, Opened, Outlet, picture};
use crate::trouble::{Kind, Trouble};
use crate::video::{EncodedFrame, FrameSource, RequestKeyframe, gop_frames};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use screen_capture::{
    portal::{self, PortalSession},
    shutdown::StopReason,
    thread::{self, CaptureControl, CaptureOptions, EncodeOptions, Sizes},
    token::TokenStore,
};
use std::{sync::Arc, time::Duration};
use streamer_client::proactive_idr::MIN_FORCED_IDR_INTERVAL;
use tokio::sync::oneshot;
use vaapi_encoder::bitstream::level_for;

/// Encoded frame rate cap for the screen
pub const SCREEN_FPS: u32 = 30;
/// Default periodic GOP for the screen (a requested IDR covers new viewers and losses)
pub const SCREEN_GOP_SECONDS: u32 = 4;
/// `level_idc` of level 4.0
const LEVEL_4_0: u8 = 40;
const STATS_INTERVAL: Duration = Duration::from_secs(10);

/// Which screen the portal gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// The one remembered, or, with `forget`, another that is remembered from then on
    Remembered { forget: bool },
    /// Asked for every time, and what is remembered stays as it is
    Asked,
}

/// How the screen is sent, whichever it is.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub mode: Mode,
    pub gop_seconds: u32,
    pub rate_control: vaapi_encoder::rate::RateControl,
    pub pacer_factor: f64,
    pub allow_unsafe_kernel: bool,
    /// Offers at least level 4.0, the most any screen needs in any mode: another may follow
    pub may_change: bool,
}

/// The system's dialog (or the restored choice), open.
struct PortalDialog {
    opening: portal::Opening,
    opened: oneshot::Receiver<Result<PortalSession, screen_capture::Error>>,
    settings: Settings,
}

/// A session of the portal, whose stream nobody reads yet.
struct ChosenScreen {
    portal: PortalSession,
    settings: Settings,
}

/// Opens the dialog. The card and its kernel are checked first: the encoder would refuse too, but
/// only after the dialog.
pub fn ask(settings: Settings, which: Which) -> Result<Box<dyn Dialog>, Trouble> {
    crate::video::check_card(settings.allow_unsafe_kernel)?;
    let checked = settings.rate_control.validate();
    checked.map_err(|e| e.to_string())?;
    gop_frames(settings.gop_seconds, SCREEN_FPS)?;
    let store = match which {
        Which::Asked => None,
        Which::Remembered { forget } => {
            let store = TokenStore::from_env().map_err(|e| format!("restore token: {e}"))?;
            if forget {
                store
                    .forget()
                    .map_err(|e| format!("forgetting the screen choice: {e}"))?;
                eprintln!("screen: forgot the stored screen choice");
            }
            Some(store)
        }
    };
    let (opening, opened) = portal::start_opening(store);
    Ok(Box::new(PortalDialog {
        opening,
        opened,
        settings,
    }))
}

impl Dialog for PortalDialog {
    fn chosen(&mut self) -> BoxFuture<'_, Result<Box<dyn Chosen>, Trouble>> {
        Box::pin(async {
            let opened = (&mut self.opened).await;
            let portal = opened
                .map_err(|_| Trouble::new(Kind::Portal, "portal: the task that opens it broke"))?
                .map_err(|e| {
                    let kind = if portal::was_cancelled(&e) {
                        Kind::Cancelled
                    } else {
                        Kind::Portal
                    };
                    Trouble::new(kind, format!("portal: {e}"))
                })?;
            let settings = self.settings;
            Ok(Box::new(ChosenScreen { portal, settings }) as Box<dyn Chosen>)
        })
    }

    fn give_up(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let Self {
                opening,
                mut opened,
                ..
            } = *self;
            opening.stop().await;
            // Chosen at the last moment
            if let Ok(Ok(portal)) = opened.try_recv() {
                close(portal).await;
            }
        })
    }
}

async fn close(portal: PortalSession) {
    if let Err(e) = portal.close().await {
        eprintln!("portal: closing the session: {e}");
    }
}

impl Chosen for ChosenScreen {
    fn give_back(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(close(self.portal))
    }

    /// Starts the capture thread publishing on `outlet`.
    fn open(
        self: Box<Self>,
        permit: EncoderPermit,
        slot: &EncoderSlot,
        outlet: Outlet,
    ) -> Result<Opened, Trouble> {
        let Self {
            mut portal,
            settings,
        } = *self;
        let begun = begin(&mut portal, settings, permit, outlet);
        match begun {
            Ok((joiner, handle, control, ready)) => Ok(Opened {
                encoder: watch(portal, joiner, handle, &control, slot),
                ready,
            }),
            Err(why) => {
                tokio::spawn(close(portal));
                Err(Trouble::new(Kind::Capture, why))
            }
        }
    }
}

type Outcome = Result<(), StopReason>;
type Begun = (
    Joiner<Outcome>,
    std::thread::JoinHandle<Outcome>,
    CaptureControl,
    BoxFuture<'static, Option<FrameSource>>,
);

fn begin(
    portal: &mut PortalSession,
    settings: Settings,
    permit: EncoderPermit,
    outlet: Outlet,
) -> Result<Begun, String> {
    let gop = gop_frames(settings.gop_seconds, SCREEN_FPS)?;
    let fd = portal
        .fd
        .take()
        .ok_or("the portal session has no PipeWire fd")?;
    // The one before it, if any, had the viewers' rate by now
    let rate_control = outlet
        .rate_bps
        .and_then(|bps| settings.rate_control.with_peak(bps))
        .unwrap_or(settings.rate_control);
    let (format_tx, format_rx) = oneshot::channel();
    let watch = outlet.frames.clone();
    let publish = outlet.frames.clone();
    // The sessions' queues, read by the encoder before each frame, and its skips
    let queue = Arc::clone(&outlet.pressure);
    let idrs = Arc::clone(&outlet.pressure);
    let options = CaptureOptions {
        stats_interval: STATS_INTERVAL,
        on_format: Some(Box::new(move |sizes| {
            let _ = format_tx.send(sizes);
        })),
        encode: Some(EncodeOptions {
            bounds: Some(settings.mode.bounds()),
            max_fps: SCREEN_FPS,
            gop_frames: gop,
            min_forced_idr_interval: MIN_FORCED_IDR_INTERVAL,
            rate_control,
            max_qp: None,
            allow_unsafe_kernel: settings.allow_unsafe_kernel,
            has_receivers: Box::new(move || watch.receiver_count() > 0),
            publish: Box::new(move |nal, pts| {
                let now = std::time::Instant::now();
                // Before the sessions have it: an IDR cancels a pending proactive one
                if crate::video::nal_type(&nal.data) == Some(7) {
                    idrs.idr_published(now);
                }
                // Fails only if the last session left after the pacer checked: nothing to do
                let _ = publish.send(EncodedFrame {
                    data: Bytes::from(nal.data),
                    pts,
                    last_in_frame: nal.last_in_frame,
                    published: now,
                });
            }),
            // Skip frames while the sessions' queues are full (see `pressure`)
            queue_wait: Some(Box::new(move || queue.max_wait(std::time::Instant::now()))),
            skipped_total: Some(Arc::clone(&outlet.skipped)),
        }),
        ..Default::default()
    };
    let joiner = Joiner::start(permit)?;
    let (control, handle) = thread::spawn(portal.node_id, fd, options)
        .map_err(|e| format!("starting the capture thread: {e}"))?;
    let reach = control.clone();
    let ready = Box::pin(async move {
        let sizes = format_rx.await.ok()?;
        Some(source(settings, sizes, outlet, reach))
    });
    Ok((joiner, handle, control, ready))
}

/// Watches for the end: the thread finishing, or the portal closing the session (then the thread is
/// told, and ends). Either way the session is closed before reporting.
fn watch(
    portal: PortalSession,
    joiner: Joiner<Outcome>,
    handle: std::thread::JoinHandle<Outcome>,
    control: &CaptureControl,
    slot: &EncoderSlot,
) -> EncoderThread {
    let (ended_tx, ended_rx) = oneshot::channel();
    let watcher = control.clone();
    tokio::spawn(async move {
        let mut done = joiner.watch(handle);
        let joined = tokio::select! {
            joined = &mut done => joined,
            () = portal.closed() => {
                watcher.portal_closed();
                done.await
            }
        };
        // When the user ended the share, the compositor already closed the session; closing
        // it again only fails
        if !matches!(joined, Ok(Ok(Err(StopReason::SharingEnded))))
            && let Err(e) = portal.close().await
        {
            eprintln!("portal: closing the session: {e}");
        }
        let outcome = match joined {
            Ok(Ok(outcome)) => outcome.map_err(|reason| {
                let kind = match &reason {
                    StopReason::SharingEnded => Kind::SharingEnded,
                    // It looked fine until it was opened
                    StopReason::Failed(why) if vaapi_encoder::gpu::is_of_the_card(why) => {
                        Kind::NoEncoder
                    }
                    _ => Kind::Capture,
                };
                Trouble::new(kind, reason.to_string())
            }),
            Ok(Err(_)) => Err(Trouble::new(Kind::Capture, "the capture thread panicked")),
            Err(e) => Err(format!("waiting for the capture thread: {e}").into()),
        };
        let _ = ended_tx.send(outcome);
    });
    let ask_to_stop = control.clone();
    EncoderThread::new(move || ask_to_stop.stop(), ended_rx, slot.clone())
}

/// What the sessions take the frames from, now that the size is known: the SDP offer announces the
/// H.264 level for the size sent.
fn source(
    settings: Settings,
    sizes: Sizes,
    outlet: Outlet,
    control: CaptureControl,
) -> FrameSource {
    let Settings {
        mode,
        gop_seconds,
        rate_control,
        pacer_factor,
        ..
    } = settings;
    let level = level_for(sizes.sent.0, sizes.sent.1, SCREEN_FPS) as u8;
    eprintln!(
        "screen: mode {}, {}, up to {SCREEN_FPS} fps, H.264 level {}.{}, IDR every \
         {gop_seconds} s, rate control {}",
        mode.describe(),
        describe_sizes(sizes),
        level / 10,
        level % 10,
        describe(rate_control)
    );
    let level = if settings.may_change {
        level.max(LEVEL_4_0)
    } else {
        level
    };
    let warm = control.clone();
    let rate = control.clone();
    let request: RequestKeyframe =
        Arc::new(move |reason| control.request_keyframe(crate::video::idr_reason(reason)));
    let mut source = FrameSource::with_requester(outlet.frames, Some(request), level)
        .with_clock(Arc::new(thread::monotonic_now))
        .with_backpressure(outlet.pressure, outlet.skipped)
        .with_warm_up(Arc::new(move || warm.warm_up()))
        .with_pacing(
            rate_control.peak_bits_per_second(),
            SCREEN_FPS,
            pacer_factor,
        );
    // CBR and VBR follow the viewers' links, up to the --bitrate; CQP has no rate to set
    if let Some(ceiling_bps) = rate_control.peak_bits_per_second() {
        source = source.with_rate_setter(crate::video::RateSetter {
            ceiling_bps,
            set: Arc::new(move |bps| {
                if let Some(new) = rate_control.with_peak(bps) {
                    rate.set_rate(new);
                }
            }),
        });
    }
    source
}

/// Opens the portal (dialog, or the restored choice), starts the capture and waits for its size. All
/// of it is in `held` from its start.
pub async fn start_screen_source(
    settings: Settings,
    which: Which,
    slot: &EncoderSlot,
    held: &mut Held,
    outlet: Outlet,
    panel: &SharedPanel,
) -> Result<FrameSource, Trouble> {
    // Before the dialog: nothing is asked for in vain
    let permit = slot.take().await?;
    let dialog = held.dialog.insert(ask(settings, which)?);
    panel.lock().unwrap().phase = Phase::Starting(Step::Screen);
    let chosen = dialog.chosen().await;
    held.dialog = None;
    let chosen = chosen?;
    panel.lock().unwrap().phase = Phase::Starting(Step::Image);
    let opened = chosen.open(permit, slot, outlet)?;
    picture(held.encoder.insert(opened.encoder), opened.ready).await
}

/// `captured 1920x1080, sending 1280x720`, for the startup line.
fn describe_sizes(sizes: Sizes) -> String {
    let ((from_w, from_h), (to_w, to_h)) = (sizes.captured, sizes.sent);
    format!("captured {from_w}x{from_h}, sending {to_w}x{to_h}")
}

/// `VBR, peak 4000 kbit/s` and the like, for the startup line.
fn describe(rate_control: vaapi_encoder::rate::RateControl) -> String {
    use vaapi_encoder::rate::{RateControl, VBR_TARGET_PERCENT};
    match rate_control {
        RateControl::Cqp => "CQP (fixed QP)".to_owned(),
        RateControl::Cbr { bits_per_second } => {
            format!("CBR {} kbit/s", bits_per_second / 1000)
        }
        RateControl::Vbr {
            peak_bits_per_second,
        } => format!(
            "VBR, peak {} kbit/s, target {VBR_TARGET_PERCENT}%",
            peak_bits_per_second / 1000
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_startup_line_tells_both_sizes() {
        let sizes = Sizes {
            captured: (1920, 1080),
            sent: Mode::Game.bounds().fit(1920, 1080),
        };
        assert_eq!(
            describe_sizes(sizes),
            "captured 1920x1080, sending 1280x720"
        );
        let sizes = Sizes {
            sent: Mode::Balanced.bounds().fit(1920, 1080),
            ..sizes
        };
        assert_eq!(
            describe_sizes(sizes),
            "captured 1920x1080, sending 1600x900"
        );
    }

    /// Whatever the screen, no mode sends more than level 4.0 allows at 30 fps: the level of
    /// the SDP offer still holds if the capture changes size while it runs.
    #[test]
    fn test_every_mode_stays_at_level_4() {
        for mode in [Mode::Game, Mode::Balanced, Mode::Watch] {
            for (w, h) in [
                (1920, 1080),
                (1920, 1200),
                (3440, 1440),
                (3840, 2160),
                (2160, 3840),
            ] {
                let (w, h) = mode.bounds().fit(w, h);
                assert_eq!(level_for(w, h, SCREEN_FPS) as u8, 40, "{mode:?} {w}x{h}");
            }
        }
    }
}
