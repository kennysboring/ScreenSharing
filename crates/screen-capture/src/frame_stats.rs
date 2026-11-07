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

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ms: u64, idr: bool, bytes: usize) -> Frame {
        Frame {
            pts: Duration::from_millis(ms),
            idr,
            bytes,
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
}
