//! Diagnostics: how long an encode takes after the encoder sat idle for a while (capture-probe
//! `--idle-sweep`). The first encode after the viewer joins costs ~110 ms even after a warm-up
//! encode at open, which points at the VCE powering down when idle; this measures from what
//! pause on that happens. Here only the schedule and the summary, which need no GPU.

use std::time::Duration;

/// Pauses before the measured encode
pub const PAUSES: [Duration; 5] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
    Duration::from_millis(4000),
];
/// Times each pause is measured
pub const REPEATS: usize = 5;
/// Encodes at the normal cadence before each pause, so every pause starts from a busy encoder
pub const BURST: usize = 5;
/// The normal cadence (30 fps)
pub const BURST_INTERVAL: Duration = Duration::from_micros(33_333);

/// The pauses in the order they run: one of each per round, so a drift over the run (clocks,
/// temperature) does not line up with the length of the pause.
pub fn schedule(pauses: &[Duration], repeats: usize) -> Vec<Duration> {
    (0..repeats).flat_map(|_| pauses.iter().copied()).collect()
}

/// The encode times measured after one pause length.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub pause: Duration,
    pub count: usize,
    pub median: Duration,
    pub min: Duration,
    pub max: Duration,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        write!(
            f,
            "pause {:>6.0} ms: {} encodes, median {:.2} ms, min {:.2} ms, max {:.2} ms",
            ms(self.pause),
            self.count,
            ms(self.median),
            ms(self.min),
            ms(self.max)
        )
    }
}

/// The median of `times` (mean of the two middle values for an even count), `None` if empty.
pub fn median(times: &[Duration]) -> Option<Duration> {
    let mut sorted = times.to_vec();
    sorted.sort();
    let n = sorted.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(sorted[n / 2]),
        _ => Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2),
    }
}

/// One summary per pause length, shortest pause first. `samples`: (pause, encode time).
pub fn summarize(samples: &[(Duration, Duration)]) -> Vec<Summary> {
    let mut pauses: Vec<Duration> = samples.iter().map(|s| s.0).collect();
    pauses.sort();
    pauses.dedup();
    pauses
        .into_iter()
        .filter_map(|pause| {
            let times: Vec<Duration> = samples
                .iter()
                .filter(|s| s.0 == pause)
                .map(|s| s.1)
                .collect();
            Some(Summary {
                pause,
                count: times.len(),
                median: median(&times)?,
                min: *times.iter().min()?,
                max: *times.iter().max()?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn test_schedule_interleaves_the_pauses() {
        let order = schedule(&[ms(250), ms(1000)], 3);
        assert_eq!(
            order,
            [ms(250), ms(1000), ms(250), ms(1000), ms(250), ms(1000)]
        );
        assert_eq!(schedule(&PAUSES, REPEATS).len(), 25);
    }

    #[test]
    fn test_median() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[ms(30), ms(10), ms(20)]), Some(ms(20)));
        assert_eq!(median(&[ms(40), ms(10), ms(20), ms(30)]), Some(ms(25)));
    }

    #[test]
    fn test_summarize_per_pause() {
        let samples = [
            (ms(1000), ms(12)),
            (ms(250), ms(11)),
            (ms(1000), ms(110)),
            (ms(250), ms(12)),
            (ms(1000), ms(11)),
        ];
        let summary = summarize(&samples);
        assert_eq!(
            summary,
            [
                Summary {
                    pause: ms(250),
                    count: 2,
                    median: Duration::from_micros(11_500),
                    min: ms(11),
                    max: ms(12),
                },
                Summary {
                    pause: ms(1000),
                    count: 3,
                    median: ms(12),
                    min: ms(11),
                    max: ms(110),
                },
            ]
        );
        assert_eq!(
            summary[1].to_string(),
            "pause   1000 ms: 3 encodes, median 12.00 ms, min 11.00 ms, max 110.00 ms"
        );
    }
}
