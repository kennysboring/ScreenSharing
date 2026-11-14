//! Diagnostics: what reading the captured picture back from its VA surface costs, for the
//! dedupe design (compare the damaged regions with a CPU mirror of the last encoded frame).
//!
//! Two phases (capture-probe `--readback-bench`):
//! 1. no portal, a synthetic NV12 surface: each read mode in turn, at 60 a second;
//! 2. the real capture at 60 fps: [`Schedule::baseline`] with no readback, then each read mode
//!    for [`Schedule::per_mode`]. Each stretch also counts the frames, the pts gaps and the
//!    buffers whose implicit fence was still pending, to show what the reads do to the capture.
//!
//! Read modes:
//! - [`Mode::Strip`]: 1920x40 (the panel strip's size, ~115 KB of NV12) with `vaGetImage`. The
//!   cros-libva pinned here only reads from (0, 0), so it is the top strip: the same bytes and
//!   the same driver path as the strip at y = 1040;
//! - [`Mode::Full`]: the whole picture (~3.1 MB).
//!
//! The design's default (a VPP blit of the damaged rectangle into a small surface, then a read
//! of that) cannot be built on the pinned cros-libva: its VA display handle is crate-private
//! and its pipeline parameter buffer loses the region pointers (see `vaapi_encoder::vpp`). It
//! needs a patched cros-libva and comes in as one more mode then.
//!
//! The statistics and the schedule are pure and tested; the reads need the `capture` feature.

use std::time::{Duration, Instant};

/// Height of the strip read in [`Mode::Strip`]: KWin's damage on a still screen is the 40 px
/// panel strip.
pub const STRIP_ROWS: u32 = 40;

/// Bytes of an NV12 picture of `width` x `height` (luma, then chroma at half height).
pub fn nv12_bytes(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height) * 3 / 2
}

/// What a stretch of the bench reads back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Nothing: how the capture runs without reads
    Baseline,
    Strip,
    Full,
}

impl Mode {
    pub const READS: [Mode; 2] = [Mode::Strip, Mode::Full];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Baseline => "no readback",
            Mode::Strip => "strip 1920x40 by vaGetImage",
            Mode::Full => "full picture by vaGetImage",
        }
    }

    fn index(self) -> usize {
        match self {
            Mode::Baseline => 0,
            Mode::Strip => 1,
            Mode::Full => 2,
        }
    }
}

/// The stretches of phase 2: a baseline, then each read mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Schedule {
    pub baseline: Duration,
    pub per_mode: Duration,
}

impl Schedule {
    pub fn new(per_mode: Duration) -> Self {
        Self {
            baseline: Duration::from_secs(10),
            per_mode,
        }
    }

    /// The stretch at `elapsed` since the first frame, `None` once the bench is over.
    pub fn mode_at(&self, elapsed: Duration) -> Option<Mode> {
        if elapsed < self.baseline {
            return Some(Mode::Baseline);
        }
        let into = elapsed - self.baseline;
        let n = (into.as_nanos() / self.per_mode.as_nanos().max(1)) as usize;
        Mode::READS.get(n).copied()
    }

    pub fn total(&self) -> Duration {
        self.baseline + self.per_mode * Mode::READS.len() as u32
    }
}

/// Smallest, middle, 95th percentile and largest of some durations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub count: usize,
    pub min: Duration,
    pub median: Duration,
    pub p95: Duration,
    pub max: Duration,
}

impl Summary {
    /// `None` for no samples. The median of an even count is the lower middle one; the 95th
    /// percentile is the sample at rank ceil(0.95 n).
    pub fn of(samples: &[Duration]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let rank = |p: f64| ((p * n as f64).ceil() as usize).clamp(1, n) - 1;
        Some(Self {
            count: n,
            min: sorted[0],
            median: sorted[(n - 1) / 2],
            p95: sorted[rank(0.95)],
            max: sorted[n - 1],
        })
    }
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        write!(
            f,
            "{} reads: min {:.2} ms, median {:.2} ms, p95 {:.2} ms, max {:.2} ms",
            self.count,
            ms(self.min),
            ms(self.median),
            ms(self.p95),
            ms(self.max)
        )
    }
}

/// One stretch of phase 2.
#[derive(Debug, Default, Clone)]
pub struct Stretch {
    first: Option<Instant>,
    last: Option<Instant>,
    frames: u64,
    reads: Vec<Duration>,
    errors: u64,
    gap_max_ns: u64,
    gaps_over_50ms: u64,
    fence_pending: u64,
    fence_checked: u64,
}

impl Stretch {
    /// Frames per second over the stretch, from its first to its last frame.
    pub fn fps(&self) -> Option<f64> {
        let span = self
            .last?
            .saturating_duration_since(self.first?)
            .as_secs_f64();
        (span > 0.0 && self.frames > 1).then(|| (self.frames - 1) as f64 / span)
    }
}

/// Phase 2: the stretches and what each saw.
#[derive(Debug, Clone)]
pub struct Bench {
    schedule: Schedule,
    start: Option<Instant>,
    last_pts_ns: Option<u64>,
    stretches: [Stretch; 3],
}

impl Bench {
    pub fn new(schedule: Schedule) -> Self {
        Self {
            schedule,
            start: None,
            last_pts_ns: None,
            stretches: Default::default(),
        }
    }

    /// A frame came at `now` (pts in ns on its own clock, if it has one; whether its implicit
    /// fence was still pending, if checked). Returns what to read for it, if anything.
    pub fn on_frame(
        &mut self,
        now: Instant,
        pts_ns: Option<u64>,
        fence_pending: Option<bool>,
    ) -> Option<Mode> {
        let start = *self.start.get_or_insert(now);
        let mode = self
            .schedule
            .mode_at(now.saturating_duration_since(start))?;
        let s = &mut self.stretches[mode.index()];
        s.first.get_or_insert(now);
        s.last = Some(now);
        s.frames += 1;
        if let Some(pts) = pts_ns {
            // A gap is counted within a stretch only (the first frame of one has none)
            if let Some(last) = self.last_pts_ns.filter(|_| s.frames > 1) {
                let gap = pts.saturating_sub(last);
                s.gap_max_ns = s.gap_max_ns.max(gap);
                s.gaps_over_50ms += u64::from(gap > 50_000_000);
            }
            self.last_pts_ns = Some(pts);
        }
        if let Some(pending) = fence_pending {
            s.fence_checked += 1;
            s.fence_pending += u64::from(pending);
        }
        (mode != Mode::Baseline).then_some(mode)
    }

    pub fn record_read(&mut self, mode: Mode, took: Duration) {
        self.stretches[mode.index()].reads.push(took);
    }

    pub fn record_error(&mut self, mode: Mode) {
        self.stretches[mode.index()].errors += 1;
    }

    pub fn is_over(&self, now: Instant) -> bool {
        self.start
            .is_some_and(|start| now.saturating_duration_since(start) >= self.schedule.total())
    }

    /// One line per stretch, the read ones compared with the baseline.
    pub fn report(&self, width: u32, height: u32) -> Vec<String> {
        let base = &self.stretches[Mode::Baseline.index()];
        let mut lines = Vec::new();
        for mode in [Mode::Baseline, Mode::Strip, Mode::Full] {
            let s = &self.stretches[mode.index()];
            let bytes = match mode {
                Mode::Baseline => 0,
                Mode::Strip => nv12_bytes(width, STRIP_ROWS),
                Mode::Full => nv12_bytes(width, height),
            };
            let reads = Summary::of(&s.reads).map_or("no reads".to_owned(), |sum| {
                format!("{} KB: {sum}", bytes / 1000)
            });
            let fps = |s: &Stretch| s.fps().map_or("-".to_owned(), |f| format!("{f:.1}"));
            let versus = if mode == Mode::Baseline {
                String::new()
            } else {
                format!(
                    " (baseline {} fps, {} over 50 ms)",
                    fps(base),
                    base.gaps_over_50ms
                )
            };
            lines.push(format!(
                "readback bench, {}: {}; {} frames, {} fps, pts gaps max {:.1} ms, {} over \
                 50 ms{versus}; fence pending {} of {}; errors {}",
                mode.label(),
                if mode == Mode::Baseline {
                    "-".to_owned()
                } else {
                    reads
                },
                s.frames,
                fps(s),
                s.gap_max_ns as f64 / 1e6,
                s.gaps_over_50ms,
                s.fence_pending,
                s.fence_checked,
                s.errors
            ));
        }
        lines
    }
}

/// Phase 1 and 2's reads: `rows` rows of `surface` from the top (the whole picture when `rows`
/// is its height) into an image, every byte then read once as a comparison would. Returns the
/// time taken.
#[cfg(feature = "capture")]
pub fn read_rows(
    surface: &vaapi_encoder::libva::Surface<()>,
    nv12: vaapi_encoder::libva::VAImageFormat,
    width: u32,
    rows: u32,
) -> Result<Duration, String> {
    let start = Instant::now();
    let image =
        vaapi_encoder::libva::Image::create_from(surface, nv12, (width, rows), (width, rows))
            .map_err(|e| format!("vaGetImage of {width}x{rows}: {e:?}"))?;
    let sum = image
        .as_ref()
        .iter()
        .fold(0u32, |sum, &byte| sum.wrapping_add(u32::from(byte)));
    std::hint::black_box(sum);
    drop(image);
    Ok(start.elapsed())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn test_nv12_sizes() {
        assert_eq!(nv12_bytes(1920, STRIP_ROWS), 115_200);
        assert_eq!(nv12_bytes(1920, 1080), 3_110_400);
    }

    #[test]
    fn test_schedule_baseline_then_each_mode() {
        let s = Schedule::new(Duration::from_secs(10));
        assert_eq!(s.mode_at(Duration::ZERO), Some(Mode::Baseline));
        assert_eq!(
            s.mode_at(Duration::from_millis(9_999)),
            Some(Mode::Baseline)
        );
        assert_eq!(s.mode_at(Duration::from_secs(10)), Some(Mode::Strip));
        assert_eq!(s.mode_at(Duration::from_secs(20)), Some(Mode::Full));
        assert_eq!(s.mode_at(Duration::from_secs(30)), None);
        assert_eq!(s.total(), Duration::from_secs(30));
    }

    #[test]
    fn test_summary_min_median_p95_max() {
        assert_eq!(Summary::of(&[]), None);
        let one = Summary::of(&[3 * MS]).expect("one");
        assert_eq!(
            (one.min, one.median, one.p95, one.max),
            (3 * MS, 3 * MS, 3 * MS, 3 * MS)
        );
        // 1..=100 ms, shuffled: median 50 (the lower middle), p95 the 95th
        let samples: Vec<Duration> = (1..=100u32).rev().map(|i| MS * i).collect();
        let s = Summary::of(&samples).expect("some");
        assert_eq!(
            (s.count, s.min, s.median, s.p95, s.max),
            (100, MS, MS * 50, MS * 95, MS * 100)
        );
        // Few samples: p95 is the largest
        let few = Summary::of(&[MS, MS * 2, MS * 9]).expect("some");
        assert_eq!((few.median, few.p95), (MS * 2, MS * 9));
    }

    #[test]
    fn test_bench_counts_each_stretch_and_asks_for_reads_only_after_the_baseline() {
        let mut b = Bench::new(Schedule {
            baseline: Duration::from_secs(1),
            per_mode: Duration::from_secs(1),
        });
        let t0 = Instant::now();
        let frame = Duration::from_micros(16_667);
        let mut asked = Vec::new();
        // 3.5 s at 60 fps; one 80 ms pts hole in the strip stretch; fences pending on every
        // 10th frame
        let mut pts = 0u64;
        for i in 0..210u32 {
            let now = t0 + frame * i;
            pts += if i == 80 { 80_000_000 } else { 16_666_667 };
            let mode = b.on_frame(now, Some(pts), Some(i % 10 == 0));
            if let Some(mode) = mode {
                b.record_read(mode, MS);
            }
            asked.push(mode);
        }
        assert_eq!(asked[0], None, "baseline: nothing to read");
        assert_eq!(asked[61], Some(Mode::Strip));
        assert_eq!(asked[121], Some(Mode::Full));
        assert!(asked[181].is_none(), "over: nothing more");
        assert!(b.is_over(t0 + Duration::from_secs(3)));
        let lines = b.report(1920, 1080);
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].starts_with("readback bench, no readback: -; 60 frames"),
            "{}",
            lines[0]
        );
        assert!(lines[1].contains("115 KB: 60 reads"), "{}", lines[1]);
        assert!(lines[1].contains("1 over 50 ms (baseline"), "{}", lines[1]);
        assert!(lines[2].contains("3110 KB: 60 reads"), "{}", lines[2]);
        assert!(lines[0].contains("fence pending 6 of 60"), "{}", lines[0]);
    }

    #[test]
    fn test_stretch_fps() {
        let t0 = Instant::now();
        let s = Stretch {
            first: Some(t0),
            last: Some(t0 + Duration::from_secs(1)),
            frames: 61,
            ..Default::default()
        };
        assert_eq!(s.fps(), Some(60.0));
        assert_eq!(Stretch::default().fps(), None);
    }
}
