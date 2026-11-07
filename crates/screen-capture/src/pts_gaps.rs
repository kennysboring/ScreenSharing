//! Diagnostics: intervals between the pts of consecutive captured frames. Only reads the pts the
//! capture already has (no mapping, no readback), so a run with just this counter shows whether
//! long holes in the capture (the ~483 ms seen in the tearing tests) also happen without the
//! pattern checker's readback.

const LONG_NS: u64 = 50_000_000;
const VERY_LONG_NS: u64 = 200_000_000;
const LARGEST: usize = 5;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Interval {
    gaps: u64,
    max_ns: u64,
    over_50: u64,
    over_200: u64,
}

impl Interval {
    fn add(&mut self, gap_ns: u64) {
        self.gaps += 1;
        self.max_ns = self.max_ns.max(gap_ns);
        self.over_50 += u64::from(gap_ns > LONG_NS);
        self.over_200 += u64::from(gap_ns > VERY_LONG_NS);
    }
}

impl std::fmt::Display for Interval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pts gaps: max {:.1} ms, over 50 ms {}, over 200 ms {}",
            self.max_ns as f64 / 1e6,
            self.over_50,
            self.over_200
        )
    }
}

#[derive(Debug, Default)]
pub struct PtsGaps {
    last: Option<u64>,
    frames: u64,
    window: Interval,
    total: Interval,
    /// (frame index, gap before it in ns), largest first
    largest: Vec<(u64, u64)>,
    /// pts that did not go forward
    not_increasing: u64,
}

impl PtsGaps {
    pub fn new() -> Self {
        Self::default()
    }

    /// The next captured frame's pts (CLOCK_MONOTONIC ns).
    pub fn add(&mut self, pts_ns: u64) {
        let index = self.frames;
        self.frames += 1;
        let Some(last) = self.last.replace(pts_ns) else {
            return;
        };
        let Some(gap) = pts_ns.checked_sub(last).filter(|&g| g > 0) else {
            self.not_increasing += 1;
            return;
        };
        self.window.add(gap);
        self.total.add(gap);
        self.largest.push((index, gap));
        self.largest.sort_by_key(|a| std::cmp::Reverse(a.1));
        self.largest.truncate(LARGEST);
    }

    /// The interval's line, then a new interval.
    pub fn take_window(&mut self) -> String {
        std::mem::take(&mut self.window).to_string()
    }

    pub fn report(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "total {} frames, {}, pts not increasing {}",
            self.frames, self.total, self.not_increasing
        )];
        let largest: Vec<String> = self
            .largest
            .iter()
            .map(|(frame, gap)| format!("frame {frame}: {:.1} ms", *gap as f64 / 1e6))
            .collect();
        lines.push(format!("largest gaps: {}", largest.join(", ")));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn test_counts_gaps_and_keeps_the_largest() {
        let mut g = PtsGaps::new();
        let mut t = 1_000 * MS;
        g.add(t);
        for gap in [16, 17, 60, 16, 483, 16, 250, 16, 70, 90] {
            t += gap * MS;
            g.add(t);
        }
        g.add(t); // a repeated pts
        let window = g.take_window();
        assert_eq!(
            window,
            "pts gaps: max 483.0 ms, over 50 ms 5, over 200 ms 2"
        );
        assert_eq!(
            g.take_window(),
            "pts gaps: max 0.0 ms, over 50 ms 0, over 200 ms 0"
        );
        let report = g.report();
        assert_eq!(
            report[0],
            "total 12 frames, pts gaps: max 483.0 ms, over 50 ms 5, over 200 ms 2, pts not \
             increasing 1"
        );
        assert_eq!(
            report[1],
            "largest gaps: frame 5: 483.0 ms, frame 7: 250.0 ms, frame 10: 90.0 ms, frame 9: \
             70.0 ms, frame 3: 60.0 ms"
        );
    }
}
