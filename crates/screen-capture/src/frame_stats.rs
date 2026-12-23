//! Diagnostics: sizes of the encoded frames (capture-probe `--encode`), to compare rate control
//! modes: IDR and P-frame sizes, the average and the peak rate, and whether a decoder buffer
//! of the VBV's size would have run dry.

use std::time::Duration;

/// One encoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub pts: Duration,
    pub idr: bool,
    pub bytes: usize,
    /// QP of its first slice, if it was read
    pub qp: Option<u8>,
}

/// Smallest, middle and largest of some sizes, plus the 95th percentile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sizes {
    pub count: usize,
    pub min: usize,
    pub median: usize,
    pub p95: usize,
    pub max: usize,
}

impl Sizes {
    pub fn of(sizes: impl Iterator<Item = usize>) -> Self {
        let mut v: Vec<usize> = sizes.collect();
        if v.is_empty() {
            return Self::default();
        }
        v.sort_unstable();
        // Nearest rank
        let rank = |p: usize| v[(v.len() * p).div_ceil(100).max(1) - 1];
        Self {
            count: v.len(),
            min: v[0],
            median: rank(50),
            p95: rank(95),
            max: v[v.len() - 1],
        }
    }
}

impl std::fmt::Display for Sizes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kb = |b: usize| b as f64 / 1000.0;
        write!(
            f,
            "{} frames, min {:.1} KB, median {:.1} KB, p95 {:.1} KB, max {:.1} KB",
            self.count,
            kb(self.min),
            kb(self.median),
            kb(self.p95),
            kb(self.max)
        )
    }
}

/// Average rate in bit/s from the first frame's pts to one frame interval after the last one
/// (`interval`), or 0 for no frames.
pub fn average_bps(frames: &[Frame], interval: Duration) -> f64 {
    let (Some(first), Some(last)) = (frames.first(), frames.last()) else {
        return 0.0;
    };
    let span = (last.pts + interval)
        .saturating_sub(first.pts)
        .as_secs_f64();
    let bits: usize = frames.iter().map(|f| f.bytes * 8).sum();
    if span > 0.0 { bits as f64 / span } else { 0.0 }
}

/// The most bits in frames whose pts fall within any `window` (frames in pts order).
pub fn peak_bits(frames: &[Frame], window: Duration) -> usize {
    let mut best = 0;
    let mut start = 0;
    let mut bits = 0;
    for frame in frames {
        bits += frame.bytes * 8;
        while frame.pts.saturating_sub(frames[start].pts) >= window {
            bits -= frames[start].bytes * 8;
            start += 1;
        }
        best = best.max(bits);
    }
    best
}

/// A decoder buffer of `size_bits` filled at `rate_bps`, full at the first frame, each frame
/// removed whole at its pts. Bits beyond the size are lost (no stuffing). Counts the frames
/// larger than what the buffer held (the decoder would wait for them) and the lowest level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VbvCheck {
    pub underflows: usize,
    pub lowest_bits: u64,
}

pub fn vbv_check(frames: &[Frame], rate_bps: u64, size_bits: u64) -> VbvCheck {
    let mut level = size_bits;
    let mut lowest = size_bits;
    let mut underflows = 0;
    let mut last: Option<Duration> = None;
    for frame in frames {
        if let Some(last) = last {
            let gap = frame.pts.saturating_sub(last);
            let added = (u128::from(rate_bps) * gap.as_nanos() / 1_000_000_000) as u64;
            level = level.saturating_add(added).min(size_bits);
        }
        last = Some(frame.pts);
        let bits = frame.bytes as u64 * 8;
        if bits > level {
            underflows += 1;
            level = 0;
        } else {
            level -= bits;
        }
        lowest = lowest.min(level);
    }
    VbvCheck {
        underflows,
        lowest_bits: lowest,
    }
}

/// One whole second of a stretch: its bits and its frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Second {
    pub bits: usize,
    pub frames: usize,
}

/// The whole seconds from `start` that end by `covered` (`frames` in pts order): `None` means
/// "as far as the frames reach", within one frame interval (34 ms), for a stretch that runs to
/// the end of the recording.
pub fn whole_seconds(frames: &[Frame], start: Duration, covered: Option<Duration>) -> Vec<Second> {
    let covered = covered.or_else(|| frames.last().map(|f| f.pts + Duration::from_millis(34)));
    let mut seconds = Vec::new();
    for second in 0u64.. {
        let lo = start + Duration::from_secs(second);
        let hi = lo + Duration::from_secs(1);
        if covered.is_none_or(|covered| hi > covered) {
            break;
        }
        let inside = frames.iter().filter(|f| f.pts >= lo && f.pts < hi);
        seconds.push(Second {
            bits: inside.clone().map(|f| f.bytes * 8).sum(),
            frames: inside.count(),
        });
    }
    seconds
}

/// What one rate step (a new rate set while the encoder runs) did to the stream, from the step
/// until the next one (or the end).
#[derive(Debug, Clone, PartialEq)]
pub struct StepReport {
    /// When the rate was set, on the frames' pts clock
    pub at: Duration,
    pub from_bps: u32,
    pub to_bps: u32,
    /// Rate of the frames in each whole second after the step (bit/s)
    pub per_second_bps: Vec<f64>,
    /// Frames in each of those seconds: the encoder budgets per frame at the declared frame
    /// rate, so more frames than that would raise the rate as much
    pub per_second_frames: Vec<usize>,
    /// What the step did to the rate, see [`RateEffect`]
    pub rate_effect: RateEffect,
    /// What it did to the P frames' QP, see [`QpEffect`]
    pub qp_effect: QpEffect,
    /// The most bits in 0.5 s starting within the first second after the step, and the new
    /// VBV (0.5 s of the new rate): a burst shows as the first well above the second
    pub max_half_second_bits: usize,
    pub vbv_bits: u64,
    /// IDRs within the step, and how many of them are off the GOP grid (not `gop_frames`
    /// frames after the previous IDR): a step must not cause one
    pub idrs: usize,
    pub idrs_off_gop: usize,
}

/// What a step did to the rate: the bits of the 0.5 s that ends at each frame after it, against
/// a threshold with [`STEP_TOLERANCE`]. Going down, the threshold is 0.5 s of the new rate.
/// Going up, it is 0.5 s of the old rate or of what the stream really sent in the second before
/// the step, whichever is more: a stream already above the old rate (a QP at its ceiling, a
/// screen that needs more) would pass 0.5 s of the old rate at the first frame without the step
/// doing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateEffect {
    /// It showed after this many frames
    Shown(usize),
    /// The step kept the rate: nothing to show
    SameRate,
    /// Going down, the second before the step already fit the new rate
    AlreadyThere,
    /// It did not show within the step: the threshold, and the nearest the stream came to it
    /// (going down the lowest 0.5 s, going up the highest)
    NotWithin {
        threshold_bits: usize,
        closest_bits: usize,
    },
}

/// What a step did to the QP of the P frames: the first one after the step whose QP is
/// [`QP_MOVE`] or more away from the middle QP of the P frames in the second before it. IDRs
/// are left out of both, their QP sits apart from the P frames' one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QpEffect {
    Moved {
        /// Frames after the step until that P frame, IDRs counted, as in [`RateEffect::Shown`]
        frames: usize,
        /// Its pts after the step's
        after: Duration,
        from: u8,
        to: u8,
        /// When an IDR came after the step and before it: the frames from that IDR (1: right
        /// after it). `None`: no IDR in between, the QP moved within the GOP
        since_idr: Option<usize>,
    },
    /// No P frame within the step moved that far from this QP
    Stayed { qp: u8 },
    /// No QP read in the second before the step, or none after it
    NotRead,
}

/// Margin on the 0.5 s thresholds of [`RateEffect`].
pub const STEP_TOLERANCE: f64 = 1.1;

/// How far a P frame's QP has to move for [`QpEffect::Moved`]: the steady P frames vary by 1.
pub const QP_MOVE: u8 = 2;

/// One [`StepReport`] per step in `steps` (`(when, new rate)`, in time order); the rate before
/// the first is `initial_bps`. `frames` in pts order.
pub fn step_report(
    frames: &[Frame],
    steps: &[(Duration, u32)],
    initial_bps: u32,
    gop_frames: u32,
) -> Vec<StepReport> {
    const HALF: Duration = Duration::from_millis(500);
    // Index of each IDR, and of the IDR before it, for the GOP check
    let idr_indexes: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter(|(_, f)| f.idr)
        .map(|(i, _)| i)
        .collect();
    let off_gop = |i: usize| {
        let position = idr_indexes.iter().position(|&x| x == i);
        match position {
            Some(0) | None => false,
            Some(p) => i - idr_indexes[p - 1] != gop_frames as usize,
        }
    };
    let mut reports = Vec::new();
    let mut from_bps = initial_bps;
    for (n, &(at, to_bps)) in steps.iter().enumerate() {
        let end = steps.get(n + 1).map(|&(t, _)| t);
        let in_step = |f: &Frame| f.pts >= at && end.is_none_or(|end| f.pts < end);
        let first = frames.iter().position(in_step).unwrap_or(frames.len());
        let after: Vec<(usize, &Frame)> = frames
            .iter()
            .enumerate()
            .skip(first)
            .take_while(|(_, f)| in_step(f))
            .collect();

        // A second is complete if it ends by the next step, or (the last step) if the frames
        // reach its end, within one frame interval
        let in_this_step: Vec<Frame> = after.iter().map(|&(_, f)| *f).collect();
        let seconds = whole_seconds(&in_this_step, at, end);
        let per_second_bps = seconds.iter().map(|s| s.bits as f64).collect();
        let per_second_frames = seconds.iter().map(|s| s.frames).collect();

        // Bits in the 0.5 s that ends at each frame after the step (earlier frames included)
        let trailing = |i: usize| -> usize {
            let pts = frames[i].pts;
            frames[..=i]
                .iter()
                .rev()
                .take_while(|f| pts.saturating_sub(f.pts) < HALF)
                .map(|f| f.bytes * 8)
                .sum()
        };
        let half_of = |bps: u32| (f64::from(bps) * HALF.as_secs_f64()) as usize;
        // The second before the step, if the frames reach back that far
        let before: Vec<&Frame> = frames[..first]
            .iter()
            .filter(|f| f.pts + Duration::from_secs(1) >= at)
            .collect();
        let whole_second_before = frames
            .first()
            .is_some_and(|f| f.pts + Duration::from_secs(1) <= at);
        let half_before =
            whole_second_before.then(|| before.iter().map(|f| f.bytes * 8).sum::<usize>() / 2);
        let rate_effect = if to_bps == from_bps {
            RateEffect::SameRate
        } else {
            let down = to_bps < from_bps;
            let threshold = if down {
                half_of(to_bps)
            } else {
                half_of(from_bps).max(half_before.unwrap_or(0))
            };
            let threshold = (threshold as f64 * STEP_TOLERANCE) as usize;
            let shown = |bits: usize| {
                if down {
                    bits <= threshold
                } else {
                    bits > threshold
                }
            };
            if down && half_before.is_some_and(shown) {
                RateEffect::AlreadyThere
            } else {
                let bits: Vec<usize> = after.iter().map(|&(i, _)| trailing(i)).collect();
                match bits.iter().position(|&b| shown(b)) {
                    Some(k) => RateEffect::Shown(k + 1),
                    None => RateEffect::NotWithin {
                        threshold_bits: threshold,
                        closest_bits: if down {
                            bits.iter().copied().min().unwrap_or(0)
                        } else {
                            bits.iter().copied().max().unwrap_or(0)
                        },
                    },
                }
            }
        };
        let qp_effect = qp_effect(&before, &after, at);
        let max_half_second_bits = after
            .iter()
            .filter(|(_, f)| f.pts < at + Duration::from_secs(1))
            .map(|&(i, f)| {
                frames[i..]
                    .iter()
                    .take_while(|g| g.pts.saturating_sub(f.pts) < HALF)
                    .map(|g| g.bytes * 8)
                    .sum::<usize>()
            })
            .max()
            .unwrap_or(0);
        let idrs = after.iter().filter(|(_, f)| f.idr).count();
        let idrs_off_gop = after.iter().filter(|&&(i, f)| f.idr && off_gop(i)).count();
        reports.push(StepReport {
            at,
            from_bps,
            to_bps,
            per_second_bps,
            per_second_frames,
            rate_effect,
            qp_effect,
            max_half_second_bits,
            vbv_bits: half_of(to_bps) as u64,
            idrs,
            idrs_off_gop,
        });
        from_bps = to_bps;
    }
    reports
}

/// [`QpEffect`] of a step at `at`, from the frames in the second `before` it and those `after`
/// it (with their indexes).
fn qp_effect(before: &[&Frame], after: &[(usize, &Frame)], at: Duration) -> QpEffect {
    let mut qps: Vec<u8> = before
        .iter()
        .filter(|f| !f.idr)
        .filter_map(|f| f.qp)
        .collect();
    if qps.is_empty() || after.iter().all(|(_, f)| f.idr || f.qp.is_none()) {
        return QpEffect::NotRead;
    }
    qps.sort_unstable();
    let from = qps[qps.len() / 2];
    let mut last_idr = None;
    for (k, &(_, f)) in after.iter().enumerate() {
        if f.idr {
            last_idr = Some(k);
            continue;
        }
        if let Some(qp) = f.qp
            && qp.abs_diff(from) >= QP_MOVE
        {
            return QpEffect::Moved {
                frames: k + 1,
                after: f.pts.saturating_sub(at),
                from,
                to: qp,
                since_idr: last_idr.map(|i| k - i),
            };
        }
    }
    QpEffect::Stayed { qp: from }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ms: u64, idr: bool, bytes: usize) -> Frame {
        Frame {
            pts: Duration::from_millis(ms),
            idr,
            bytes,
            qp: None,
        }
    }

    #[test]
    fn test_sizes() {
        assert_eq!(Sizes::of([].into_iter()), Sizes::default());
        let s = Sizes::of((1..=100).rev());
        assert_eq!(
            (s.count, s.min, s.median, s.p95, s.max),
            (100, 1, 50, 95, 100)
        );
        let s = Sizes::of([7].into_iter());
        assert_eq!((s.min, s.median, s.p95, s.max), (7, 7, 7, 7));
        assert_eq!(
            Sizes::of([1000, 3000, 2000].into_iter()).to_string(),
            "3 frames, min 1.0 KB, median 2.0 KB, p95 3.0 KB, max 3.0 KB"
        );
    }

    #[test]
    fn test_average_bps_over_the_span_plus_one_interval() {
        // 30 frames of 1000 bytes at 30 fps: 240 kbit over 1 s
        let frames: Vec<Frame> = (0..30)
            .map(|i| Frame {
                pts: Duration::from_micros(33_333 * i),
                idr: false,
                bytes: 1000,
                qp: None,
            })
            .collect();
        let bps = average_bps(&frames, Duration::from_micros(33_333));
        assert!((bps / 240_000.0 - 1.0).abs() < 1e-4, "{bps}");
        assert_eq!(average_bps(&[], Duration::from_millis(33)), 0.0);
    }

    #[test]
    fn test_peak_bits_in_a_window() {
        let frames = [
            frame(0, true, 100),
            frame(500, false, 10),
            frame(999, false, 10),
            frame(1000, false, 50),
            frame(1500, false, 100),
        ];
        // Windows of 1 s ending at each frame: (.., 999]: 120 bytes; (0, 1000]: 70;
        // (500, 1500]: 10 + 50 + 100 = 160
        assert_eq!(peak_bits(&frames, Duration::from_secs(1)), 160 * 8);
        assert_eq!(peak_bits(&[], Duration::from_secs(1)), 0);
    }

    #[test]
    fn test_vbv_check() {
        // 1000 bit/s into a 1000-bit buffer
        let ok = [
            frame(0, true, 100),
            frame(500, false, 50),
            frame(1000, false, 60),
        ];
        // 1000 - 800 = 200; + 500 - 400 = 300; + 500 - 480 = 320
        assert_eq!(
            vbv_check(&ok, 1000, 1000),
            VbvCheck {
                underflows: 0,
                lowest_bits: 200
            }
        );
        // A second large frame right after the first one does not fit
        let burst = [frame(0, true, 100), frame(100, false, 100)];
        assert_eq!(vbv_check(&burst, 1000, 1000).underflows, 1);
        // The level never goes above the size
        let idle = [frame(0, false, 125), frame(10_000, false, 125)];
        assert_eq!(vbv_check(&idle, 1000, 1000).lowest_bits, 0);
        assert_eq!(vbv_check(&idle, 1000, 1000).underflows, 0);
    }

    /// 30 fps from `start_ms`: `frames` frames of `bytes`, an IDR every `gop` frames counting
    /// from `first_idr` (None: no IDR).
    fn stream(start_ms: u64, sizes: &[usize], idr_every: usize) -> Vec<Frame> {
        sizes
            .iter()
            .enumerate()
            .map(|(i, &bytes)| Frame {
                pts: Duration::from_micros(start_ms * 1000 + i as u64 * 33_333),
                idr: i % idr_every == 0,
                bytes,
                qp: None,
            })
            .collect()
    }

    #[test]
    fn test_step_down_takes_effect_and_keeps_the_gop() {
        // 4 Mbit/s (16 666 B a frame) for 5 s, then 1 Mbit/s (4 166 B) after the step at 5 s,
        // the encoder taking 6 frames to follow; an IDR every 60 frames throughout
        let mut sizes = vec![16_666; 150];
        sizes.extend(vec![16_666; 6]);
        sizes.extend(vec![4_166; 144]);
        let frames = stream(0, &sizes, 60);
        let step = Duration::from_micros(150 * 33_333);
        let r = &step_report(&frames, &[(step, 1_000_000)], 4_000_000, 60)[0];
        assert_eq!((r.from_bps, r.to_bps), (4_000_000, 1_000_000));
        // The last 0.5 s fits 550 kbit once the 6 late big frames have left it: 6 + 15 or 16
        let RateEffect::Shown(effect) = r.rate_effect else {
            panic!("it shows: {:?}", r.rate_effect);
        };
        assert!((20..=22).contains(&effect), "{effect}");
        assert_eq!(r.qp_effect, QpEffect::NotRead);
        assert_eq!(r.per_second_bps.len(), 5);
        assert!((r.per_second_bps[3] - 999_840.0).abs() < 1_000.0);
        // 33.333 ms apart: 30 frames a second, give or take the one on a second's edge
        assert_eq!(r.per_second_frames.len(), 5);
        assert!(r.per_second_frames.iter().all(|n| (29..=31).contains(n)));
        assert_eq!(r.per_second_frames.iter().sum::<usize>(), 150);
        assert_eq!(r.vbv_bits, 500_000);
        assert!(
            r.max_half_second_bits > 500_000,
            "the 6 late frames: a burst over the new VBV"
        );
        // IDRs at frames 180 and 240, both on the 60-frame grid
        assert_eq!((r.idrs, r.idrs_off_gop), (2, 0));
    }

    /// The `--sequence qp` run of 2026-12-23 (rate-steps-vbr-qp-20261223-171020), at 30 fps: 2M
    /// with QP 45, then 1M/51, 1M/42, 4M/42 every 12 s. The screen needs ~1.8 Mbit/s even at QP
    /// 50, so 1M is never reached; the GOP IDR lands 7 frames after each step; the QP follows
    /// one frame after the step, except at the second one (the ceiling stays in Mesa).
    fn qp_sequence() -> (Vec<Frame>, Vec<(Duration, u32)>) {
        let frames = (0..1440usize)
            .map(|i| {
                let idr = i % 60 == 7;
                // (P bytes, P QP, IDR bytes, IDR QP)
                let (p, qp, idr_bytes, idr_qp) = match i {
                    0..=360 => (10_000, 45, 55_000, 42),
                    361..=1080 => (7_500, 50, 33_000, 49),
                    _ => (13_000, 41, 100_000, 40),
                };
                Frame {
                    pts: Duration::from_micros(i as u64 * 33_333),
                    idr,
                    bytes: if idr { idr_bytes } else { p },
                    qp: Some(if idr { idr_qp } else { qp }),
                }
            })
            .collect::<Vec<_>>();
        let steps = [(360, 1_000_000), (720, 1_000_000), (1080, 4_000_000)]
            .map(|(i, bps)| (frames[i].pts, bps))
            .to_vec();
        (frames, steps)
    }

    #[test]
    fn test_a_step_down_the_stream_cannot_reach_shows_in_the_qp_not_the_rate() {
        let (frames, steps) = qp_sequence();
        let r = &step_report(&frames, &steps, 2_000_000, 60)[0];
        // 0.5 s of 1M with the margin; at QP 50 the stream sends ~1.8M
        let RateEffect::NotWithin {
            threshold_bits,
            closest_bits,
        } = r.rate_effect
        else {
            panic!("{:?}", r.rate_effect);
        };
        assert_eq!(threshold_bits, 550_000);
        assert!(closest_bits > 850_000, "{closest_bits}");
        assert_eq!(
            r.qp_effect,
            QpEffect::Moved {
                frames: 2,
                after: Duration::from_micros(33_333),
                from: 45,
                to: 50,
                since_idr: None
            },
            "the frame after the step, 6 frames before the GOP's IDR"
        );
    }

    #[test]
    fn test_a_step_that_keeps_the_rate_shows_nothing_and_the_qp_stays() {
        let (frames, steps) = qp_sequence();
        let r = &step_report(&frames, &steps, 2_000_000, 60)[1];
        assert_eq!(
            r.rate_effect,
            RateEffect::SameRate,
            "it used to say 1 frame"
        );
        assert_eq!(r.qp_effect, QpEffect::Stayed { qp: 50 });
    }

    #[test]
    fn test_a_step_up_from_a_stream_above_the_old_rate_is_measured_from_the_stream() {
        let (frames, steps) = qp_sequence();
        let r = &step_report(&frames, &steps, 2_000_000, 60)[2];
        // The second before sent 1.8M: 0.5 s of it with the margin is the threshold, not 0.5 s
        // of 1M (which the 0.5 s before the step already passed: it used to say 1 frame). The
        // first frame at QP 41 (104 kbit instead of 60) carries the 0.5 s over it.
        assert_eq!(r.rate_effect, RateEffect::Shown(2));
        assert!(matches!(
            r.qp_effect,
            QpEffect::Moved {
                frames: 2,
                from: 50,
                to: 41,
                since_idr: None,
                ..
            }
        ));
        // Nothing changes at a step up: never above the stream's own rate
        let flat = stream(0, &[7_500; 720], 60);
        let r = &step_report(&flat, &[(flat[360].pts, 4_000_000)], 1_000_000, 60)[0];
        assert!(
            matches!(r.rate_effect, RateEffect::NotWithin { .. }),
            "{:?}",
            r.rate_effect
        );
    }

    #[test]
    fn test_a_qp_that_waits_for_the_next_idr_says_so() {
        let mut frames = stream(0, &[8_000; 300], 60);
        for (i, f) in frames.iter_mut().enumerate() {
            // The new QP only from the IDR at frame 180, the step at 160
            f.qp = Some(if i < 180 { 45 } else { 50 });
        }
        let r = &step_report(&frames, &[(frames[160].pts, 1_000_000)], 2_000_000, 60)[0];
        assert!(matches!(
            r.qp_effect,
            QpEffect::Moved {
                frames: 22,
                since_idr: Some(1),
                ..
            }
        ));
        // 8 000 B at 30 fps is 1.92M: it never fits 1M, and it already fit 8M before the step
        assert_eq!(
            r.rate_effect,
            RateEffect::NotWithin {
                threshold_bits: 550_000,
                closest_bits: 16 * 64_000
            }
        );
        let r = &step_report(&frames, &[(frames[160].pts, 8_000_000)], 16_000_000, 60)[0];
        assert_eq!(r.rate_effect, RateEffect::AlreadyThere);
    }

    #[test]
    fn test_whole_seconds() {
        // 100 frames of 1 000 B, 40 ms apart (25 fps, exact): 0 to 3.96 s
        let frames: Vec<Frame> = (0..100u64)
            .map(|i| Frame {
                pts: Duration::from_millis(i * 40),
                idr: i == 0,
                bytes: 1_000,
                qp: None,
            })
            .collect();
        let all = whole_seconds(&frames, Duration::ZERO, None);
        assert_eq!(
            all.len(),
            3,
            "the 4th second ends after the last frame + 34 ms"
        );
        assert_eq!(
            all[0],
            Second {
                bits: 200_000,
                frames: 25
            }
        );
        // Cut at 2.5 s: two whole seconds
        let cut = whole_seconds(&frames, Duration::ZERO, Some(Duration::from_millis(2_500)));
        assert_eq!(cut.len(), 2);
        // From 0.5 s: frames 13 to 37 in the first second
        let later = whole_seconds(&frames, Duration::from_millis(500), None);
        assert_eq!(later.len(), 3);
        assert_eq!(later[0].frames, 25);
        assert!(whole_seconds(&[], Duration::ZERO, None).is_empty());
    }

    #[test]
    fn test_an_idr_caused_by_a_step_is_off_the_gop() {
        let mut frames = stream(0, &[10_000; 200], 60);
        // An extra IDR right after the step at frame 100
        frames[100].idr = true;
        let step = frames[100].pts;
        let r = &step_report(&frames, &[(step, 2_000_000)], 4_000_000, 60)[0];
        // Frame 100 (40 after the IDR at 60) and frame 120 (20 after it) are both off the grid
        assert_eq!(r.idrs_off_gop, 2);
    }

    #[test]
    fn test_step_up_on_a_still_screen_never_shows() {
        // The screen needs 1 Mbit/s whatever the rate: going up shows nothing
        let frames = stream(0, &[4_166; 300], 60);
        let r = &step_report(
            &frames,
            &[(Duration::from_secs(5), 4_000_000)],
            1_000_000,
            60,
        )[0];
        assert_eq!(
            r.rate_effect,
            RateEffect::NotWithin {
                threshold_bits: 550_000,
                // 15 or 16 frames of 33 328 bits
                closest_bits: 16 * 33_328
            }
        );
    }

    #[test]
    fn test_steps_split_the_frames() {
        let frames = stream(0, &[4_166; 600], 60);
        let r = step_report(
            &frames,
            &[
                (Duration::from_secs(5), 1_000_000),
                (Duration::from_secs(10), 4_000_000),
            ],
            4_000_000,
            60,
        );
        assert_eq!(r.len(), 2);
        assert_eq!(r[1].from_bps, 1_000_000);
        // Each step's seconds end at the next step
        assert_eq!(r[0].per_second_bps.len(), 5);
    }
}
