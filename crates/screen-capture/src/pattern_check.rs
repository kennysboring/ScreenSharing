//! Diagnostics: checks a sequence of pictures of the tearing pattern ([`crate::pattern`]) for
//! torn frames, repeated or skipped N, and latency against the generator's commit log. Used on
//! captured DMA-BUFs (capture thread) and on decoded H.264 frames (capture-probe
//! --verify-h264), with the same counting.

use crate::pattern::{Located, TornKind, Verdict, check_frame, locate};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    path::Path,
};

/// Consecutive pictures without all three bands before the pattern is searched for again
const RELOCATE_AFTER: u32 = 30;
const TORN_EXAMPLES: usize = 10;
const BAND_NAMES: [&str; 3] = ["top", "middle", "bottom"];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub consistent: u64,
    pub partial: u64,
    pub torn_bands: u64,
    pub torn_strip: u64,
    pub mixed_geometry: u64,
    pub stale_layout: u64,
    pub no_code: u64,
    /// Pictures before the pattern was found
    pub not_located: u64,
}

impl Counts {
    fn add(&mut self, verdict: Option<&Verdict>) {
        *match verdict {
            Some(Verdict::Consistent(_)) => &mut self.consistent,
            Some(Verdict::Partial(_)) => &mut self.partial,
            Some(Verdict::Torn(TornKind::Bands)) => &mut self.torn_bands,
            Some(Verdict::Torn(TornKind::StripOnly)) => &mut self.torn_strip,
            Some(Verdict::MixedGeometry) => &mut self.mixed_geometry,
            Some(Verdict::StaleLayout) => &mut self.stale_layout,
            Some(Verdict::NoCode) => &mut self.no_code,
            None => &mut self.not_located,
        } += 1;
    }

    pub fn total(&self) -> u64 {
        self.readable() + self.mixed_geometry + self.stale_layout + self.no_code + self.not_located
    }

    /// Pictures where the pattern was read (consistent, partial or torn)
    pub fn readable(&self) -> u64 {
        self.consistent + self.partial + self.torn_bands + self.torn_strip
    }
}

impl std::fmt::Display for Counts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "readable {} of {} (consistent {}, partial {}, TORN between bands {}, TORN in the \
             strip only {}) | mixed geometry {}, stale layout {}, no code {}, not located {}",
            self.readable(),
            self.total(),
            self.consistent,
            self.partial,
            self.torn_bands,
            self.torn_strip,
            self.mixed_geometry,
            self.stale_layout,
            self.no_code,
            self.not_located
        )
    }
}

/// One checked picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub n: Option<u32>,
    /// Capture time (spa_meta_header.pts), CLOCK_MONOTONIC ns
    pub pts_ns: Option<u64>,
    /// When the encoded frame was published, CLOCK_MONOTONIC ns (encoded path only)
    pub publish_ns: Option<u64>,
    pub verdict: &'static str,
    /// Whether the buffer's implicit fence was still pending when it reached us, checked
    /// without waiting before the VPP (capture path only)
    pub fence_before_vpp: Option<bool>,
}

fn label(verdict: Option<&Verdict>) -> &'static str {
    match verdict {
        Some(Verdict::Consistent(_)) => "consistent",
        Some(Verdict::Partial(_)) => "partial",
        Some(Verdict::Torn(TornKind::Bands)) => "torn-bands",
        Some(Verdict::Torn(TornKind::StripOnly)) => "torn-strip",
        Some(Verdict::MixedGeometry) => "mixed-geometry",
        Some(Verdict::StaleLayout) => "stale-layout",
        Some(Verdict::NoCode) => "no-code",
        None => "not-located",
    }
}

#[derive(Default)]
pub struct PatternChecker {
    located: Option<Located>,
    /// Pictures in a row missing a band that was there when the pattern was found
    missing_streak: u32,
    /// A band read another geometry generation: the window changed size
    stale: bool,
    locates: u32,
    window: Counts,
    total: Counts,
    torn_examples: Vec<String>,
    records: Vec<Record>,
}

impl PatternChecker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the pattern should be searched for: not found yet, its geometry changed, or a
    /// band has been missing for a while.
    pub fn needs_locate(&self) -> bool {
        self.located.is_none() || self.stale || self.missing_streak >= RELOCATE_AFTER
    }

    /// Searches the picture for the pattern; keeps the previous location if it is not found.
    pub fn locate(&mut self, luma: &impl Fn(u32, u32) -> Option<u8>, width: u32, height: u32) {
        if let Some(found) = locate(luma, width, height) {
            if self.located != Some(found) {
                self.locates += 1;
                eprintln!(
                    "pattern: found at x {}, bands at y {:?}, generation {} (picture {})",
                    found.layout.band_x,
                    found.layout.band_y,
                    found.generation,
                    self.records.len()
                );
            }
            self.located = Some(found);
            self.missing_streak = 0;
            self.stale = false;
        }
    }

    /// Checks one picture and records it.
    pub fn check(
        &mut self,
        luma: &impl Fn(u32, u32) -> Option<u8>,
        pts_ns: Option<u64>,
        publish_ns: Option<u64>,
        fence_before_vpp: Option<bool>,
    ) {
        let index = self.records.len();
        let check = self.located.as_ref().map(|at| check_frame(luma, at, 2));
        let verdict = check.as_ref().map(|c| c.verdict.clone());
        self.window.add(verdict.as_ref());
        self.total.add(verdict.as_ref());
        let all_bands = match (&check, &self.located) {
            (Some(c), Some(at)) => c
                .bands
                .iter()
                .zip(at.present)
                .all(|(b, p)| !p || b.is_some()),
            _ => false,
        };
        self.missing_streak = if all_bands {
            0
        } else {
            self.missing_streak + 1
        };
        if verdict == Some(Verdict::StaleLayout) {
            self.stale = true;
        }
        if let Some(check) = &check
            && let Verdict::Torn(kind) = check.verdict
            && self.torn_examples.len() < TORN_EXAMPLES
        {
            let read: Vec<String> = check
                .bands
                .iter()
                .zip(BAND_NAMES)
                .map(|(code, name)| match code {
                    Some(c) => format!("{name} {}", c.n),
                    None => format!("{name} -"),
                })
                .collect();
            let runs: Vec<String> = check
                .strip_runs
                .iter()
                .map(|(from, to, v)| format!("rows {from}-{to}: low byte {v}"))
                .collect();
            let cut = check
                .cut()
                .map_or("-".to_owned(), |(a, b)| format!("between rows {a} and {b}"));
            self.torn_examples.push(format!(
                "picture {index}: {} | bands {} | cut {cut} | strip {}",
                match kind {
                    TornKind::Bands => "bands differ",
                    TornKind::StripOnly => "strip only",
                },
                read.join(", "),
                runs.join("; ")
            ));
        }
        self.records.push(Record {
            n: check.as_ref().and_then(|c| c.n()),
            pts_ns,
            publish_ns,
            verdict: label(verdict.as_ref()),
            fence_before_vpp,
        });
    }

    /// Writes one line per picture (`picture,n,pts_ns,publish_ns,verdict,fence_before_vpp`) to
    /// a new file.
    pub fn write_records(&self, path: &Path) -> io::Result<()> {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        let mut out = io::BufWriter::new(file);
        writeln!(out, "picture,n,pts_ns,publish_ns,verdict,fence_before_vpp")?;
        let opt = |v: Option<u64>| v.map_or(String::new(), |v| v.to_string());
        for (i, r) in self.records.iter().enumerate() {
            writeln!(
                out,
                "{i},{},{},{},{},{}",
                r.n.map_or(String::new(), |n| n.to_string()),
                opt(r.pts_ns),
                opt(r.publish_ns),
                r.verdict,
                r.fence_before_vpp
                    .map_or(String::new(), |p| u8::from(p).to_string())
            )?;
        }
        out.flush()
    }

    /// The interval's counts, then a new interval.
    pub fn take_window(&mut self) -> Counts {
        std::mem::take(&mut self.window)
    }

    /// The final report: counts, torn examples, sequence and latency.
    pub fn report(&self, commits: Option<&HashMap<u32, u64>>) -> Vec<String> {
        let mut lines = vec![
            format!("total {}", self.total),
            format!("pattern located {} time(s)", self.locates),
        ];
        lines.extend(self.torn_examples.iter().map(|t| format!("  torn {t}")));
        let ns: Vec<Option<u32>> = self.records.iter().map(|r| r.n).collect();
        lines.push(sequence_stats(&ns).to_string());
        let peeked: Vec<bool> = self
            .records
            .iter()
            .filter_map(|r| r.fence_before_vpp)
            .collect();
        if !peeked.is_empty() {
            lines.push(format!(
                "fence still pending when the buffer arrived (checked before the VPP, without \
                 waiting): {} of {}",
                peeked.iter().filter(|&&p| p).count(),
                peeked.len()
            ));
        }
        if let Some(commits) = commits {
            let lag = |at: fn(&Record) -> Option<u64>| {
                latency_stats(self.records.iter().filter_map(|r| {
                    let commit = *commits.get(&r.n?)?;
                    Some(at(r)? as i64 - commit as i64)
                }))
            };
            let missing = self
                .records
                .iter()
                .filter(|r| r.n.is_some_and(|n| !commits.contains_key(&n)))
                .count();
            match lag(|r| r.pts_ns) {
                Some(stats) => lines.push(format!("latency pts - commit: {stats}")),
                None => lines.push("latency pts - commit: no frame to measure".to_owned()),
            }
            if let Some(stats) = lag(|r| r.publish_ns) {
                lines.push(format!("latency encoded (published) - commit: {stats}"));
            }
            if missing > 0 {
                lines.push(format!(
                    "{missing} picture(s) show an N missing from the log"
                ));
            }
        }
        lines
    }
}

/// How N moves from one readable picture to the next.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SequenceStats {
    /// Pictures compared (consecutive readable pairs)
    pub pairs: u64,
    /// Same N as the previous picture
    pub repeated: u64,
    /// N advanced by exactly 1
    pub next: u64,
    /// N advanced by more than 1, and the total of N values skipped
    pub jumps: u64,
    pub skipped: u64,
    pub largest_jump: u32,
    /// N went down
    pub backwards: u64,
}

impl std::fmt::Display for SequenceStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sequence: {} pairs, +1 {}, repeated {}, jumps {} ({} N skipped, largest +{}), \
             backwards {}",
            self.pairs,
            self.next,
            self.repeated,
            self.jumps,
            self.skipped,
            self.largest_jump,
            self.backwards
        )
    }
}

/// Compares each readable picture's N with the previous readable one.
pub fn sequence_stats(ns: &[Option<u32>]) -> SequenceStats {
    let mut stats = SequenceStats::default();
    let readable: Vec<u32> = ns.iter().flatten().copied().collect();
    for pair in readable.windows(2) {
        stats.pairs += 1;
        let (a, b) = (pair[0], pair[1]);
        match b.cmp(&a) {
            std::cmp::Ordering::Equal => stats.repeated += 1,
            std::cmp::Ordering::Less => stats.backwards += 1,
            std::cmp::Ordering::Greater if b - a == 1 => stats.next += 1,
            std::cmp::Ordering::Greater => {
                stats.jumps += 1;
                stats.skipped += u64::from(b - a - 1);
                stats.largest_jump = stats.largest_jump.max(b - a);
            }
        }
    }
    stats
}

#[derive(Debug, PartialEq)]
pub struct LatencyStats {
    pub count: usize,
    pub min_ms: f64,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

impl std::fmt::Display for LatencyStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} frames, min {:.2} ms, median {:.2} ms, p95 {:.2} ms, max {:.2} ms",
            self.count, self.min_ms, self.median_ms, self.p95_ms, self.max_ms
        )
    }
}

/// Min, median, p95 (nearest rank) and max of latencies in ns.
pub fn latency_stats(latencies_ns: impl Iterator<Item = i64>) -> Option<LatencyStats> {
    let mut sorted: Vec<i64> = latencies_ns.collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_unstable();
    let ms = |ns: i64| ns as f64 / 1e6;
    let rank =
        |p: f64| sorted[((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len()) - 1];
    Some(LatencyStats {
        count: sorted.len(),
        min_ms: ms(sorted[0]),
        median_ms: ms(rank(0.5)),
        p95_ms: ms(rank(0.95)),
        max_ms: ms(sorted[sorted.len() - 1]),
    })
}

/// The generator's log: `n,commit_ns,...` lines after a header. Malformed lines are skipped.
pub fn load_commit_log(path: &Path) -> io::Result<HashMap<u32, u64>> {
    Ok(parse_commit_log(&fs::read_to_string(path)?))
}

fn parse_commit_log(text: &str) -> HashMap<u32, u64> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split(',');
            let n = fields.next()?.trim().parse().ok()?;
            let ns = fields.next()?.trim().parse().ok()?;
            Some((n, ns))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::{self, Layout};

    const W: u32 = 1920;
    const H: u32 = 1080;

    fn draw(n: u32, generation: u8, height: u32) -> Vec<u8> {
        let layout = Layout::for_size(W, height).unwrap();
        let mut buf = vec![0u8; (W * H * 4) as usize];
        pattern::draw(&mut buf, W as usize * 4, W, height, &layout, n, generation);
        buf
    }

    fn luma_of(buf: Vec<u8>) -> impl Fn(u32, u32) -> Option<u8> {
        move |x, y| (x < W && y < H).then(|| buf[((y * W + x) * 4 + 1) as usize])
    }

    #[test]
    fn test_sequence_stats() {
        let ns = [Some(1), Some(2), None, Some(3), Some(3), Some(6), Some(5)];
        assert_eq!(
            sequence_stats(&ns),
            SequenceStats {
                pairs: 5,
                repeated: 1,
                next: 2,
                jumps: 1,
                skipped: 2,
                largest_jump: 3,
                backwards: 1,
            }
        );
    }

    #[test]
    fn test_latency_stats() {
        assert_eq!(latency_stats([].into_iter()), None);
        // 1..=20 ms: median rank 10, p95 rank 19
        let stats = latency_stats((1..=20).rev().map(|ms| ms * 1_000_000)).unwrap();
        assert_eq!(stats.count, 20);
        assert_eq!(
            (stats.min_ms, stats.median_ms, stats.p95_ms, stats.max_ms),
            (1.0, 10.0, 19.0, 20.0)
        );
    }

    #[test]
    fn test_parse_commit_log() {
        let log = parse_commit_log(
            "n,commit_ns,width,height,generation\n0,100,1920,1080,0\n1,200\nbroken\n2,x\n3, 400 ,1,1,1\n",
        );
        assert_eq!(log.len(), 3);
        assert_eq!((log[&0], log[&1], log[&3]), (100, 200, 400));
    }

    #[test]
    fn test_checker_counts_torn_and_latency() {
        let mut checker = PatternChecker::new();
        assert!(checker.needs_locate());
        checker.locate(&luma_of(draw(10, 0, H)), W, H);
        assert!(!checker.needs_locate());
        // 10, 11, 11 (repeat), 13 (one skipped), then a picture torn at row 600
        for n in [10, 11, 11, 13] {
            checker.check(
                &luma_of(draw(n, 0, H)),
                Some(u64::from(n) * 1000 + 5_000_000),
                None,
                Some(n == 13),
            );
        }
        let (a, b) = (draw(14, 0, H), draw(15, 0, H));
        let cut = 600 * W as usize * 4;
        let torn = [&a[..cut], &b[cut..]].concat();
        checker.check(&luma_of(torn), None, None, None);

        let window = checker.take_window();
        assert_eq!(
            (window.consistent, window.torn_bands, window.readable()),
            (4, 1, 5)
        );
        assert_eq!(checker.take_window(), Counts::default());

        let commits: HashMap<u32, u64> = (0..20).map(|n| (n, u64::from(n) * 1000)).collect();
        let report = checker.report(Some(&commits));
        assert!(report[0].contains("readable 5 of 5"), "{report:?}");
        assert!(report[0].contains("TORN between bands 1"), "{report:?}");
        let torn = report
            .iter()
            .find(|l| l.contains("torn picture 4"))
            .unwrap();
        assert!(torn.contains("bands differ") && torn.contains("between rows 598 and 600"));
        assert!(
            report
                .iter()
                .any(|l| l.contains("repeated 1") && l.contains("1 N skipped"))
        );
        assert!(
            report
                .iter()
                .any(|l| l.starts_with("latency pts") && l.contains("median 5.00 ms")),
            "{report:?}"
        );
        assert!(
            report
                .iter()
                .any(|l| l.contains("before the VPP") && l.ends_with("1 of 4"))
        );

        let path = std::env::temp_dir().join(format!("pattern-records-{}.csv", std::process::id()));
        let _ = fs::remove_file(&path);
        checker.write_records(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let _ = fs::remove_file(&path);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "picture,n,pts_ns,publish_ns,verdict,fence_before_vpp"
        );
        assert_eq!(lines[1], "0,10,5010000,,consistent,0");
        assert_eq!(lines[4], "3,13,5013000,,consistent,1");
        assert_eq!(lines[5], "4,,,,torn-bands,");
    }

    #[test]
    fn test_a_new_geometry_relocates_instead_of_tearing() {
        let mut checker = PatternChecker::new();
        checker.locate(&luma_of(draw(1, 0, H)), W, H);
        checker.check(&luma_of(draw(1, 0, H)), None, None, None);
        // The window shrinks to 1012 rows: generation 1, bands moved
        let short = draw(2, 1, 1012);
        checker.check(&luma_of(short.clone()), None, None, None);
        assert!(checker.needs_locate(), "stale layout asks for a new search");
        checker.locate(&luma_of(short.clone()), W, H);
        assert!(!checker.needs_locate());
        checker.check(&luma_of(short), None, None, None);
        let total = checker.report(None);
        assert!(total[0].contains("TORN between bands 0"), "{total:?}");
        assert!(total[0].contains("TORN in the strip only 0"), "{total:?}");
        assert!(total[0].contains("consistent 2") && total[0].contains("stale layout 1"));
        assert!(total[1].contains("located 2 time(s)"));
    }

    #[test]
    fn test_a_band_missing_for_a_while_relocates() {
        let mut checker = PatternChecker::new();
        let buf = draw(3, 0, H);
        checker.locate(&luma_of(buf.clone()), W, H);
        // Cover the bottom band
        let layout = Layout::for_size(W, H).unwrap();
        let mut covered = buf;
        let row = W as usize * 4;
        let y = layout.band_y[2] as usize;
        covered[y * row..(y + 64) * row].fill(90);
        for _ in 0..RELOCATE_AFTER - 1 {
            checker.check(&luma_of(covered.clone()), None, None, None);
        }
        assert!(!checker.needs_locate());
        checker.check(&luma_of(covered), None, None, None);
        assert!(checker.needs_locate());
    }
}
