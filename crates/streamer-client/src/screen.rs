//! `--source screen` (feature `screen`): the screen through the ScreenCast portal, captured and
//! encoded on a dedicated thread (crates/screen-capture), with the same structure as the VA-API
//! test source, and scaled down to what the [`Mode`] sends:
//! - the capture thread publishes each NAL on the shared broadcast;
//! - it idles while no session is subscribed (`receiver_count() == 0`);
//! - IDRs on request (subscribe, PLI/FIR) go through its PipeWire channel, at most one per second.
//!
//! If the share ends outside the app (KDE's indicator, the portal), [`EncoderThread::ended`]
//! resolves with an error and the program exits with it.

use crate::encoder_slot::{EncoderSlot, EncoderThread, Joiner};
use crate::mode::Mode;
use crate::panel::{Phase, SharedPanel, Step};
use crate::transmission::Held;
use crate::trouble::{Kind, Trouble};
use crate::video::{EncodedFrame, FrameSource, RequestKeyframe, gop_frames};
use bytes::Bytes;
use screen_capture::{
    portal,
    shutdown::StopReason,
    thread::{self, CaptureOptions, EncodeOptions, Sizes},
    token::TokenStore,
};
use std::{sync::Arc, time::Duration};
use streamer_client::proactive_idr::MIN_FORCED_IDR_INTERVAL;
use tokio::sync::{broadcast, oneshot};
use vaapi_encoder::bitstream::level_for;

/// Encoded frame rate cap for the screen
pub const SCREEN_FPS: u32 = 30;
/// Default periodic GOP for the screen (a requested IDR covers new viewers and losses)
pub const SCREEN_GOP_SECONDS: u32 = 4;
/// How long the PipeWire negotiation may take after the portal answered
const FORMAT_TIMEOUT: Duration = Duration::from_secs(15);
const STATS_INTERVAL: Duration = Duration::from_secs(10);

/// Which screen the portal gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// The one remembered, or, with `forget`, another that is remembered from then on
    Remembered { forget: bool },
    /// Asked for every time, and what is remembered stays as it is
    Asked,
}

/// Opens the portal (dialog, or the restored choice), starts the capture thread publishing on
/// `frames`, and waits for the negotiated size: the SDP offer announces the H.264 level for the
/// size sent. The capture is in `held` from its start.
#[allow(clippy::too_many_arguments)]
pub async fn start_screen_source(
    slot: &EncoderSlot,
    held: &mut Held,
    frames: broadcast::Sender<EncodedFrame>,
    mode: Mode,
    gop_seconds: u32,
    which: Which,
    rate_control: vaapi_encoder::rate::RateControl,
    pacer_factor: f64,
    allow_unsafe_kernel: bool,
    panel: &SharedPanel,
) -> Result<FrameSource, Trouble> {
    // Before the portal dialog: the encoder would refuse too, but only after it
    crate::video::check_encode_kernel(allow_unsafe_kernel)
        .map_err(|e| Trouble::new(Kind::Kernel, e))?;
    rate_control.validate().map_err(|e| e.to_string())?;
    let gop = gop_frames(gop_seconds, SCREEN_FPS)?;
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
    // Before the dialog too: nothing is asked for in vain
    let permit = slot.take().await?;
    panel.lock().unwrap().phase = Phase::Starting(Step::Screen);
    let (opening, opened) = portal::start_opening(store);
    held.portal = Some(opening);
    let mut portal = opened
        .await
        .map_err(|_| "portal: the task that opens it broke")?
        .map_err(|e| {
            let kind = if portal::was_cancelled(&e) {
                Kind::Cancelled
            } else {
                Kind::Portal
            };
            Trouble::new(kind, format!("portal: {e}"))
        })?;
    panel.lock().unwrap().phase = Phase::Starting(Step::Image);
    let fd = portal
        .fd
        .take()
        .ok_or("the portal session has no PipeWire fd")?;

    let (format_tx, format_rx) = oneshot::channel();
    let watch = frames.clone();
    let publish = frames.clone();
    // The sessions' queues, read by the encoder before each frame, and its skips
    let pressure = crate::pressure::QueuePressure::new();
    let queue = Arc::clone(&pressure);
    let idrs = Arc::clone(&pressure);
    let skipped = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let options = CaptureOptions {
        stats_interval: STATS_INTERVAL,
        on_format: Some(Box::new(move |sizes| {
            let _ = format_tx.send(sizes);
        })),
        encode: Some(EncodeOptions {
            bounds: Some(mode.bounds()),
            max_fps: SCREEN_FPS,
            gop_frames: gop,
            min_forced_idr_interval: MIN_FORCED_IDR_INTERVAL,
            rate_control,
            max_qp: None,
            allow_unsafe_kernel,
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
            skipped_total: Some(Arc::clone(&skipped)),
        }),
        ..Default::default()
    };
    let joiner = Joiner::start(permit)?;
    let (control, handle) = thread::spawn(portal.node_id, fd, options)
        .map_err(|e| format!("starting the capture thread: {e}"))?;

    // Watches for the end: the thread finishing, or the portal closing the session (then the
    // thread is told, and ends). Either way the session is closed before reporting.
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
                let kind = match reason {
                    StopReason::SharingEnded => Kind::SharingEnded,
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
    let capture = held.encoder.insert(EncoderThread::new(
        move || ask_to_stop.stop(),
        ended_rx,
        slot.clone(),
    ));

    let sizes = match tokio::time::timeout(FORMAT_TIMEOUT, format_rx).await {
        Ok(Ok(sizes)) => sizes,
        // The thread ended before negotiating: its outcome says why
        Ok(Err(_)) => {
            let why = capture.ended().await.err();
            let why = why.unwrap_or_else(|| Trouble::new(Kind::Capture, ""));
            return Err(Trouble::new(why.kind, format!("screen capture: {why}")));
        }
        Err(_) => {
            let _ = capture.stop().await;
            let why = format!(
                "screen capture: no video format negotiated within {} s",
                FORMAT_TIMEOUT.as_secs()
            );
            return Err(Trouble::new(Kind::Capture, why));
        }
    };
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
    let warm = control.clone();
    let rate = control.clone();
    let request: RequestKeyframe =
        Arc::new(move |reason| control.request_keyframe(crate::video::idr_reason(reason)));
    let mut source = FrameSource::with_requester(frames, Some(request), level)
        .with_clock(Arc::new(thread::monotonic_now))
        .with_backpressure(pressure, skipped)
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
    Ok(source)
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
