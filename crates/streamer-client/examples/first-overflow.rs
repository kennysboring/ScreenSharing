//! Item 50, a study in the rate simulator (`streamer_client::rate_sim`), no GPU and no network:
//! the first overflow of a tight link, and what would shorten the stall it costs. Of it, the
//! streamer has C2 since item 51 (`proactive_idr`, with limits of its own: row 51).
//!
//!   cargo run --release -p streamer-client --example first-overflow               # both parts
//!   cargo run --release -p streamer-client --example first-overflow -- --seeds 200
//!   cargo run --release -p streamer-client --example first-overflow -- --per-seed E2 [OPTION]
//!
//! First E2's stall in the first 12 s: its distribution with the model as at item 49 and as
//! corrected here, and what it goes with (the target reached, the periodic IDR in the overflow).
//! Then the options, alone and together, over E2, A, H, C, G and I1:
//! - A: the first climb at 3% of the ceiling per second over 1.8 Mbit/s (6% under it);
//! - B: the first climb stops at 1.8 Mbit/s until two reports in a row have the RTT within 30
//!   ms of the lowest;
//! - C: an IDR without waiting for the browser's PLI ([`Rule`]: a report interval losing 10% or
//!   more, with a resend refused as too old in it; the queue under 100 ms);
//! - D: the streamer as at item 50, none of them;
//! - C2, not one of the item's: C with the loss and the refusal up to one report interval apart,
//!   in any order (C misses the runs where the refusals come after the lossy report);
//! - 51: C2 as the streamer did it at item 51, waiting 1 s at most and at most once every 5 s.
//!
//! The stalls are analyze.py's (0.5 s samples; 1 s or more), whole if they start in the window;
//! the p90 is the 18th of 20.
//!
//! Results (2026-12-17, seeds 1-20; in brackets seeds 1-200; since item 51 C's loss is the
//! browser's own count, not the report's fraction). "Run": seconds of stall over the whole run,
//! mean: an option that only puts the overflow off past 12 s shows there.
//!
//! ```text
//!        E2 stall<12 s     E2   E2 fps  E2    E2     A stall<12 s   H stall 30-42 s  C: 4M at  C fps
//!        med  p90  max     run  15 s    PLIs  drop%  med  p90  max  med  p90  max    med s     15 s
//! D      3.5  4.0 (4.0) 4.0  2.33  15.3  0.60  0.52   3.8  4.5  4.5  4.0  4.0  4.0    12.2      26.0
//! A      3.5  4.0 (4.0) 4.5  2.27  15.6  0.55  0.35   0.0  1.0  4.0  4.0  4.0  4.0    21.2      24.7
//! B      3.5  4.0 (4.0) 4.5  3.12  14.3  0.75  0.54   0.5  2.5  3.0  4.0  4.0  4.5    15.0      24.2
//! C      1.8  3.5 (3.5) 4.0  1.57  16.3  0.15  0.53   2.8  4.5  4.5  2.5  3.0  3.0    12.2      26.0
//! A+B    1.8  4.0 (4.0) 4.5  2.20  15.8  0.45  0.29   0.0  1.0  1.0  4.0  4.0  4.5    24.0      22.9
//! A+C    1.8  3.5 (4.0) 4.0  1.60  16.5  0.20  0.34   0.0  1.0  4.0  3.0  3.5  4.0    21.2      24.7
//! B+C    2.0  3.5 (4.0) 4.5  2.17  15.4  0.30  0.54   0.5  2.5  3.0  3.0  3.0  3.5    15.0      24.2
//! A+B+C  0.8  4.0 (4.0) 4.5  1.68  16.4  0.20  0.30   0.0  1.0  1.0  2.5  3.5  3.5    24.0      22.9
//! C2     1.8  3.0 (3.0) 3.5  1.43  16.5  0.05  0.53   2.5  4.5  4.5  2.5  3.0  3.0    12.2      26.0
//! 51     1.8  3.5 (3.5) 4.0  1.52  16.4  0.15  0.53   3.5  4.5  4.5  3.5  4.0  4.0    12.2      26.0
//! ```
//!
//! 51 against C2 is its 5 s: an IDR that loses packets in the link's buffer cannot be followed by
//! another before the PLI (`rate-sim --item-51` has the cooldowns side by side).
//!
//! C, G and I1 never stall for an overflow (I1's 1.0 s is its start, the same in every option)
//! and pay A's and B's slower climb alike: G and I1 as C.
//!
//! - What decides the stall is whether the buffer drops before the first decrease: without a
//!   drop, none (63 of 200 seeds); with one, 131 of 137 stall, 111 of them for 2.5 s or more,
//!   until the PLI 3 s later or an IDR that comes whole. Over ~2.3 Mbit/s at the first
//!   decrease 92 of 96 stall, under it 39 of 104. The periodic IDR among the drops (111 of the
//!   137) is not the cause: with no periodic IDR at all 132 of 200 stall for 2.5 s or more.
//! - A and B do not shorten E2's stall: at 1.8 Mbit/s the pacer's 1.3 x still fits the link, so
//!   B's reports are clear and it overflows later (more stall over the run), and A overflows
//!   with fewer drops but one lost packet freezes the picture as long. A helps the link with
//!   room for it (A, 3 Mbit/s: p90 4.5 -> 1.0 s), at 9 s more to the ceiling on C.
//! - C costs nothing on C, G and I1 (it never fires there). Its p90 stays near 3.5 s: some
//!   refusals come after the lossy report, not before it (C2 takes those), and some of its IDRs
//!   go into the link's full buffer, which the pacer's queue does not show, and lose packets.
//!
//! The model is the one of the study ([`Model::before_item_52`]), not the simulator's default now. Hypotheses of the model: the PLI exactly 3 s after the last picture; the buffer as tbf's 400
//! ms FIFO (a router's own may be longer or manage its queue); IDRs of 87 KB (E2's recorded ones
//! were 78-91: with `--idr-bytes 78500 --seeds 200` the p90s are D 4.0, A 4.0, B 4.5, C 3.5, A+C
//! 3.5, C2 3.0); the time between the lossy report and the refusals, which decides whether C
//! fires, checked against no recording (the log has the refusals only every 10 s).

use std::time::Duration;
use streamer_client::proactive_idr::Rule;
use streamer_client::rate_adapt::Tuning;
use streamer_client::rate_sim::{
    self, Current, Model, Outcome, RampGate, Scenario, StartRamp, Summary,
};
use streamer_client::send_pacer::DEFAULT_PACER_FACTOR;

const SCENARIOS: [&str; 6] = ["E2", "A", "H", "C", "G", "I1"];
/// The first climb's options act over this, bit/s
const KNEE_BPS: f64 = 1_800_000.0;

#[derive(Debug, Clone, Copy)]
struct Candidate {
    name: &'static str,
    ramp: StartRamp,
    idr: Option<Rule>,
}

fn candidates() -> Vec<Candidate> {
    let slow = Some((KNEE_BPS, 0.03));
    let gate = Some(RampGate {
        at_bps: KNEE_BPS,
        reports: 2,
        rise: Duration::from_millis(30),
    });
    // As studied: a loss of 10% (the streamer's is 5% now, or 2% with 5 refusals), no limit to
    // the wait, no cooldown
    let as_at_51 = Rule {
        loss: 0.10,
        low_loss: None,
        ..Rule::default()
    };
    let idr_apart = |apart| {
        Some(Rule {
            apart,
            max_wait: Duration::MAX,
            cooldown: Duration::ZERO,
            ..as_at_51
        })
    };
    let idr = idr_apart(0);
    let make = |name, slow, gate, idr| Candidate {
        name,
        ramp: StartRamp { slow, gate },
        idr,
    };
    vec![
        make("D", None, None, None),
        make("A", slow, None, None),
        make("B", None, gate, None),
        make("C", None, None, idr),
        make("A+B", slow, gate, None),
        make("A+C", slow, None, idr),
        make("B+C", None, gate, idr),
        make("A+B+C", slow, gate, idr),
        make("C2", None, None, idr_apart(1)),
        make("51", None, None, Some(as_at_51)),
    ]
}

/// What one run gives the tables.
struct Run {
    seed: u64,
    outcome: Outcome,
    summary: Summary,
}

fn runs(name: &str, model: &Model, candidate: &Candidate, seeds: u64) -> Vec<Run> {
    let scenario = Scenario::by_name(name).expect("a scenario");
    let tuning = Tuning {
        proactive_idr: candidate.idr,
        ..Tuning::default()
    };
    (1..=seeds)
        .map(|seed| {
            let mut control = Current::with_start_ramp(model.ceiling_bps, tuning, candidate.ramp);
            let outcome = rate_sim::run(&scenario, &mut control, model, DEFAULT_PACER_FACTOR, seed);
            let summary = outcome.summary(model.ceiling_bps, rate_sim::link_drop(&scenario));
            Run {
                seed,
                outcome,
                summary,
            }
        })
        .collect()
}

impl Run {
    /// Seconds of stalls of 1 s or more starting in [`from`, `from` + 12 s).
    fn stall(&self, from: u64) -> f64 {
        let (from, to) = (Duration::from_secs(from), Duration::from_secs(from + 12));
        self.summary
            .stall_list
            .iter()
            .filter(|&&(at, _)| at >= from && at < to)
            .map(|(_, length)| length.as_secs_f64())
            .fold(0.0, |a, b| a + b)
    }

    /// Frames a second over the first 15 s.
    fn fps_15(&self) -> f64 {
        let at = Duration::from_secs(15);
        let frames = self
            .outcome
            .decoded_windows
            .iter()
            .rfind(|&&(t, _)| t <= at)
            .map_or(0, |&(_, frames)| frames);
        f64::from(frames) / at.as_secs_f64()
    }

    /// The first decrease: when, and the rate it left.
    fn first_decrease(&self) -> Option<(f64, u32)> {
        self.outcome
            .changes
            .iter()
            .find(|&&(_, from, to)| to < from)
            .map(|&(at, from, _)| (at.as_secs_f64(), from / 1000))
    }

    /// The buffer dropped packets of an IDR in the first 12 s.
    fn idr_hit(&self) -> bool {
        self.outcome
            .idr_log
            .iter()
            .any(|&(at, hit)| hit && at < Duration::from_secs(12))
    }

    fn dropped(&self) -> bool {
        self.outcome
            .drops
            .first()
            .is_some_and(|&at| at < Duration::from_secs(12))
    }
}

/// The nearest-rank quantile (the 18th of 20 for 0.9), and the median as the middle two's mean.
fn quantile(values: &[f64], q: f64) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n == 0 {
        return f64::NAN;
    }
    if q == 0.5 && n.is_multiple_of(2) {
        return (v[n / 2 - 1] + v[n / 2]) / 2.0;
    }
    v[((q * n as f64).ceil() as usize).clamp(1, n) - 1]
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len().max(1) as f64
}

fn spread(values: &[f64]) -> String {
    format!(
        "{:>4.1} {:>4.1} {:>4.1}",
        quantile(values, 0.5),
        quantile(values, 0.9),
        quantile(values, 1.0)
    )
}

/// E2 with the streamer as it is: does the model show the recorded stall, and what decides it.
fn print_model(model: &Model, seeds: u64) {
    let now = *model;
    // The model as at item 49: the first tick 0.7 s after the join, a NACK asked 10 times at most
    let item_49 = Model {
        first_tick_anywhere: false,
        nack_retries: 10,
        ..now
    };
    println!(
        "E2, the streamer as it is, {seeds} seeds: stall >= 1 s in the first 12 s\n\
         model        | median p90 max s | runs with 0 / 1-2 / 2.5+ s | lossy RR max % | too old \
         median | PLI at s, median"
    );
    let d = candidates()[0];
    for (name, model) in [
        ("item 49", item_49),
        ("item 50", now),
        // 0dc4d80, the build of the recorded 1.0 s
        ("50, start 45", now.item_45_start()),
        // Not a build: what is left without a periodic IDR in the overflow
        (
            "50, no GOP",
            Model {
                gop_frames: u32::MAX,
                ..now
            },
        ),
    ] {
        let runs = runs("E2", &model, &d, seeds);
        let stalls: Vec<f64> = runs.iter().map(|r| r.stall(0)).collect();
        let count = |from: f64, to: f64| stalls.iter().filter(|&&s| s >= from && s < to).count();
        let lossy: Vec<&Run> = runs.iter().filter(|r| r.stall(0) >= 2.5).collect();
        let of = |f: &dyn Fn(&Run) -> f64| -> Vec<f64> { lossy.iter().map(|r| f(r)).collect() };
        println!(
            "{name:<12} | {}   | {:>7} / {:>3} / {:>4}         | {:>14.1} | {:>14.0} | {:>6.1}",
            spread(&stalls),
            count(0.0, 0.5),
            count(0.5, 2.5),
            count(2.5, f64::INFINITY),
            quantile(&of(&|r| r.outcome.report_loss_max * 100.0), 0.5),
            quantile(&of(&|r| r.outcome.denied[0] as f64), 0.5),
            quantile(
                &of(&|r| r
                    .outcome
                    .pli_log
                    .first()
                    .map_or(f64::NAN, |t| t.as_secs_f64())),
                0.5
            ),
        );
    }
    println!(
        "recorded: 0 (8e4407c), 4.0, 4.0, and 1.0 s (0dc4d80); lossy reports 20.7 and 18.0% \
         (11.7); too old 2078 and 2239; PLI at 9.7 and 9.2 s"
    );

    let runs = runs("E2", &now, &d, seeds);
    println!("\nwhat the stall goes with (model as corrected), runs: stall 0 / under 2.5 / 2.5+ s");
    let row = |label: &str, keep: &dyn Fn(&Run) -> bool| {
        let stalls: Vec<f64> = runs
            .iter()
            .filter(|r| keep(r))
            .map(|r| r.stall(0))
            .collect();
        println!(
            "  {label:<58} {:>3} / {:>3} / {:>3}",
            stalls.iter().filter(|&&s| s < 0.5).count(),
            stalls.iter().filter(|&&s| (0.5..2.5).contains(&s)).count(),
            stalls.iter().filter(|&&s| s >= 2.5).count()
        );
    };
    let over = |r: &Run| r.first_decrease().is_some_and(|(_, from)| from > 2_300);
    row("first decrease from over 2.3 Mbit/s", &over);
    row("first decrease from 2.3 Mbit/s or less", &|r| !over(r));
    row("nothing dropped", &|r| !r.dropped());
    row("dropped, no IDR among it", &|r| r.dropped() && !r.idr_hit());
    row("dropped packets of an IDR", &|r| r.idr_hit());
}

fn print_options(model: &Model, seeds: u64) {
    let candidates = candidates();
    // Every run apart from the others: a thread per option
    let all: Vec<Vec<Vec<Run>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .iter()
            .map(|c| {
                scope.spawn(move || {
                    SCENARIOS
                        .iter()
                        .map(|name| runs(name, model, c, seeds))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("a run"))
            .collect()
    });
    println!(
        "\noptions, {seeds} seeds (H 30-42 s: the same stall from when its link drops to 2.5)\n\
         scen option | stall<12 s: med  p90  max | H 30-42 s | 4M at s: med  max | fps 15 s | \
         PLIs | IDRs (C's) | drop% mean  max | stall run s | goodput>20"
    );
    for (i, name) in SCENARIOS.iter().enumerate() {
        for (c, per_scenario) in candidates.iter().zip(&all) {
            let runs = &per_scenario[i];
            let of = |f: &dyn Fn(&Run) -> f64| -> Vec<f64> { runs.iter().map(f).collect() };
            let ceiling = of(&|r| {
                r.summary
                    .ceiling_at
                    .map_or(f64::INFINITY, |t| t.as_secs_f64())
            });
            let dropped = of(&|r| r.summary.dropped_share * 100.0);
            println!(
                "{name:<4} {:<6} |        {}     | {:>9} | {:>9} {:>8} | {:>8.1} | {:>4.2} | \
                 {:>4.1} ({:>4.2}) | {:>5.2} {:>5.2}     | {:>11.2} | {:>6.0}",
                c.name,
                spread(&of(&|r| r.stall(0))),
                if *name == "H" {
                    spread(&of(&|r| r.stall(30))).trim().to_owned()
                } else {
                    "-".to_owned()
                },
                seconds(quantile(&ceiling, 0.5)),
                seconds(quantile(&ceiling, 1.0)),
                mean(&of(&|r| r.fps_15())),
                mean(&of(&|r| f64::from(r.outcome.plis))),
                mean(&of(&|r| f64::from(r.outcome.idrs))),
                mean(&of(&|r| r.outcome.proactive_idrs.len() as f64)),
                mean(&dropped),
                quantile(&dropped, 1.0),
                mean(&of(&|r| r.summary.stall_time.as_secs_f64())),
                mean(&of(&|r| r.summary.goodput_after_20 / 1000.0)),
            );
        }
    }
    print_against_d(&candidates, &all);
}

fn seconds(s: f64) -> String {
    if s.is_finite() {
        format!("{s:.1}")
    } else {
        "-".to_owned()
    }
}

/// Seed by seed against D (the same screen, loss and report times; what follows the first
/// difference diverges): how many are worse and better, and the mean difference.
fn print_against_d(candidates: &[Candidate], all: &[Vec<Vec<Run>>]) {
    type Metric = (&'static str, f64, fn(&Run) -> f64);
    // Higher is worse in every one; the tolerance a seed's difference must pass
    let metrics: [Metric; 7] = [
        ("stall<12 s", 0.4, |r| r.stall(0)),
        ("stall run s", 0.4, |r| r.summary.stall_time.as_secs_f64()),
        ("fps 15 s (less)", 0.5, |r| -r.fps_15()),
        ("PLIs", 0.5, |r| f64::from(r.outcome.plis)),
        ("drop %", 0.05, |r| r.summary.dropped_share * 100.0),
        ("goodput>20 kbit/s (less)", 50.0, |r| {
            -r.summary.goodput_after_20 / 1000.0
        }),
        ("4M later, s", 0.5, |r| {
            r.summary.ceiling_at.map_or(0.0, |t| t.as_secs_f64())
        }),
    ];
    println!("\nworse than D in the mean: metric +mean difference (seeds worse/better)");
    for (c, runs) in candidates.iter().zip(all).skip(1) {
        for (i, name) in SCENARIOS.iter().enumerate() {
            let worse: Vec<String> = metrics
                .iter()
                .filter_map(|(metric, tolerance, f)| {
                    let diffs: Vec<f64> = runs[i]
                        .iter()
                        .zip(&all[0][i])
                        .map(|(r, d)| f(r) - f(d))
                        .collect();
                    let up = diffs.iter().filter(|&&d| d > *tolerance).count();
                    let down = diffs.iter().filter(|&&d| d < -tolerance).count();
                    let by = mean(&diffs);
                    (by > tolerance / 10.0 && up > 0)
                        .then(|| format!("{metric} +{by:.2} ({up}/{down})"))
                })
                .collect();
            if !worse.is_empty() {
                println!("  {:<6} {name:<3} {}", c.name, worse.join("; "));
            }
        }
    }
}

/// One scenario and option, seed by seed: what happened around the first overflow.
fn print_per_seed(name: &str, option: &str, seeds: u64) {
    let candidates = candidates();
    let candidate = candidates
        .iter()
        .find(|c| c.name == option)
        .expect("D, A, B, C, A+B, A+C, B+C, A+B+C, C2 or 51");
    let window = Duration::from_secs(if name == "H" { 45 } else { 15 });
    println!(
        "{name}, option {option}, the first {} s (IDRs: x lost packets in the buffer)\n\
         seed | first decrease s, from kbit/s | first drop s | drops | IDRs at s | PLIs at s | \
         C's IDRs at s | stalls",
        window.as_secs()
    );
    let times = |v: &[Duration]| {
        v.iter()
            .filter(|&&t| t < window)
            .map(|t| format!("{:.1}", t.as_secs_f64()))
            .collect::<Vec<_>>()
            .join(" ")
    };
    for r in runs(name, &Model::default().before_item_52(), candidate, seeds) {
        let o = &r.outcome;
        let idrs: Vec<String> = o
            .idr_log
            .iter()
            .filter(|(t, _)| *t < window)
            .map(|(t, hit)| format!("{:.1}{}", t.as_secs_f64(), if *hit { "x" } else { "" }))
            .collect();
        let stalls: Vec<String> = r
            .summary
            .stall_list
            .iter()
            .filter(|(t, _)| *t < window)
            .map(|(t, l)| format!("{:.1} for {:.1}", t.as_secs_f64(), l.as_secs_f64()))
            .collect();
        println!(
            "{:>4} | {:>5} {:>5} | {:>4} | {:>4} | {} | {} | {} | {}",
            r.seed,
            r.first_decrease()
                .map_or("-".to_owned(), |(t, _)| format!("{t:.1}")),
            r.first_decrease()
                .map_or("-".to_owned(), |(_, from)| from.to_string()),
            o.drops
                .first()
                .map_or("-".to_owned(), |t| format!("{:.1}", t.as_secs_f64())),
            o.drops.iter().filter(|&&t| t < window).count(),
            idrs.join(" "),
            times(&o.pli_log),
            times(&o.proactive_idrs.iter().map(|p| p.at).collect::<Vec<_>>()),
            stalls.join(", "),
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let after = |flag: &str, n: usize| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + n))
            .filter(|v| !v.starts_with("--"))
            .cloned()
    };
    let seeds: u64 = after("--seeds", 1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    if let Some(name) = after("--per-seed", 1) {
        let option = after("--per-seed", 2).unwrap_or("D".to_owned());
        print_per_seed(&name, &option, seeds);
        return;
    }
    // `--idr-bytes N`: the IDRs' mean size (the model's 87000; E2's recorded ones ~78-91 KB)
    let mut model = Model::default().before_item_52();
    if let Some(bytes) = after("--idr-bytes", 1).and_then(|v| v.parse().ok()) {
        model.idr_bytes = bytes;
    }
    print_model(&model, seeds);
    print_options(&model, seeds);
}
