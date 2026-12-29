//! The first climb in the rate simulator (`streamer_client::rate_sim`) at `--bitrate 6M`: as before
//! (6% of the ceiling per second from 1.5 Mbit/s), multiplied (`Tuning::fast_start`), or from a
//! higher start; on a link with room, on links of 2, 3 and 5 Mbit/s, with a 300 ms RTT and with
//! random loss. No GPU, no network.
//!
//!   cargo run --release -p streamer-client --example fast-start                # 200 seeds
//!   cargo run --release -p streamer-client --example fast-start -- --seeds 40
//!   cargo run --release -p streamer-client --example fast-start -- --fill 0.9  # a game's P frames
//!
//! `--sweep`: links of 2 to 6 Mbit/s, 0.25 apart. `--link A,B`: only these links. "rate at": when
//! the target first got to 90% of what it is from 20 s on. `--fill X`: the P frames take X of the
//! target and nothing more at the QP's ceiling (the model's moving page takes 0.9, and 3.4 Mbit/s
//! at least).

use std::time::Duration;
use streamer_client::rate_adapt::{FastStart, Tuning};
use streamer_client::rate_sim::{self, Current, Loss, Model, Outcome, Scenario};
use streamer_client::send_pacer::DEFAULT_PACER_FACTOR;

const CEILING: u32 = 6_000_000;
const S: Duration = Duration::from_secs(1);

struct Start {
    name: &'static str,
    tuning: Tuning,
    from: Option<u32>,
}

fn starts() -> Vec<Start> {
    let fast = |name, factor, up_to| Start {
        name,
        tuning: Tuning {
            fast_start: Some(FastStart {
                factor,
                up_to,
                lasts: 15 * S,
            }),
            ..Tuning::default()
        },
        from: None,
    };
    let before = |name, from| Start {
        name,
        tuning: Tuning::before_fast_start(),
        from,
    };
    vec![
        before("before", None),
        Start {
            name: "now",
            tuning: Tuning::default(),
            from: None,
        },
        fast("x1.20 to 75%", 1.2, 0.75),
        fast("x1.25 to 100%", 1.25, 1.0),
        fast("x1.35 to 75%", 1.35, 0.75),
        before("from 2.5M", Some(2_500_000)),
        before("from 4M", Some(4_000_000)),
        before("from 6M", Some(6_000_000)),
    ]
}

/// The links: name, scenario, each way.
fn links() -> Vec<(&'static str, Scenario, Duration)> {
    let ms = Duration::from_millis;
    let link = |bps: u32, loss: Loss| Scenario {
        link: vec![(Duration::ZERO, bps)],
        loss,
        duration: 60 * S,
        ..Scenario::by_name("C").expect("C")
    };
    vec![
        ("clean", link(100_000_000, Loss::None), ms(50)),
        ("7 Mbit/s", link(7_000_000, Loss::None), ms(50)),
        ("6 Mbit/s", link(6_000_000, Loss::None), ms(50)),
        ("4.5 Mbit/s", link(4_500_000, Loss::None), ms(50)),
        ("4 Mbit/s", link(4_000_000, Loss::None), ms(50)),
        ("2.5 Mbit/s", link(2_500_000, Loss::None), ms(50)),
        ("5 Mbit/s", link(5_000_000, Loss::None), ms(50)),
        ("3 Mbit/s", link(3_000_000, Loss::None), ms(50)),
        ("2 Mbit/s", link(2_000_000, Loss::None), ms(50)),
        ("RTT 300 ms", link(100_000_000, Loss::None), ms(150)),
        ("5M, RTT 300", link(5_000_000, Loss::None), ms(150)),
        ("loss 1%", link(100_000_000, Loss::Random(0.01)), ms(50)),
        ("loss 3%", link(100_000_000, Loss::Random(0.03)), ms(50)),
        ("Wi-Fi 1", Scenario::wifi(), ms(2)),
        ("Wi-Fi 2", Scenario::wifi_2(), ms(2)),
    ]
}

struct Row {
    settled: f64,
    /// When the target first got to 4.5 Mbit/s
    at_4_5: f64,
    /// The mean target of the first 10 s
    first_10: f64,
    queue_ms: f64,
    dropped: f64,
    dropped_after: f64,
    stall: f64,
    fps: f64,
    decreases: f64,
}

/// The first 20 s and, apart, the rest.
fn row(o: &Outcome, link_bps: u32) -> Row {
    let s = o.summary(CEILING, None);
    let first: Vec<_> = o.seconds.iter().filter(|s| s.at < 20 * S).collect();
    let buffer = 400.0 + 4_000.0 * 8.0 * 1000.0 / f64::from(link_bps);
    let sent = (o.sent_bytes - o.sent_bytes_after_20).max(1) as f64;
    // Where the rate is from 20 s on, less 10%: when the target first got there
    let after = o.seconds.iter().filter(|s| s.at >= 20 * S);
    let usual = 0.9 * mean(after.map(|s| f64::from(s.target_bps)));
    let settled = o
        .seconds
        .iter()
        .find(|s| f64::from(s.target_bps) >= usual)
        .map_or(o.duration, |s| s.at);
    let at_4_5 = o.seconds.iter().find(|s| s.target_bps >= 4_490_000);
    let of_first_10 = o.seconds.iter().filter(|s| s.at < 10 * S);
    let (sum, n) = of_first_10.fold((0.0, 0.0), |(sum, n), s| {
        (sum + f64::from(s.target_bps), n + 1.0)
    });
    Row {
        settled: settled.as_secs_f64(),
        at_4_5: at_4_5.map_or(f64::INFINITY, |s| s.at.as_secs_f64()),
        first_10: sum / n / 1e6,
        queue_ms: first.iter().map(|s| s.queue_max).fold(0.0, f64::max) * buffer,
        dropped: (o.dropped_bytes - o.dropped_bytes_after_20) as f64 * 100.0 / sent,
        dropped_after: s.dropped_share_after_20 * 100.0,
        stall: s
            .stall_list
            .iter()
            .filter(|&&(at, _)| at < 20 * S)
            .fold(0.0, |sum, &(_, l)| sum + l.as_secs_f64()),
        fps: first.iter().map(|s| f64::from(s.decoded)).sum::<f64>() / 20.0,
        decreases: s.decreases as f64,
    }
}

fn mean(values: impl Iterator<Item = f64>) -> f64 {
    let (sum, n) = values.fold((0.0, 0.0), |(s, n), v| (s + v, n + 1.0));
    sum / n
}

fn quantile(values: impl Iterator<Item = f64>, q: f64) -> f64 {
    let mut v: Vec<f64> = values.collect();
    v.sort_by(f64::total_cmp);
    v[((q * v.len() as f64).ceil() as usize).clamp(1, v.len()) - 1]
}

/// Every seed, on half the cores.
fn rows(scenario: &Scenario, model: &Model, start: &Start, seeds: u64) -> Vec<Row> {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get() as u64);
    let cores = (cores / 2).max(1);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..cores)
            .map(|w| {
                scope.spawn(move || {
                    (1..=seeds)
                        .filter(|seed| seed % cores == w)
                        .map(|seed| {
                            let mut control = Current::new(CEILING, start.tuning);
                            if let Some(bps) = start.from {
                                control = control.starting_at(bps);
                            }
                            let factor = DEFAULT_PACER_FACTOR;
                            let o = rate_sim::run(scenario, &mut control, model, factor, seed);
                            row(&o, scenario.link[0].1)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let done = workers.into_iter().map(|w| w.join().expect("a run"));
        done.flatten().collect()
    })
}

/// Every start over links of 2 to 6 Mbit/s, 0.25 apart: where the steps of one start meet the rate
/// of one link is chance, and a few links alone say little.
fn sweep(model: &Model, seeds: u64) {
    println!(
        "{seeds} seeds of each link, the first 20 s, mean of the links; and 100 Mbit/s\n\
         start         | 4.5M at s | 90% at s | drop %: 2-3 M  3-4.5 M  4.5-6 M | \
         stall s: 2-3 M  3-4.5 M  4.5-6 M"
    );
    let link = |bps: u32| Scenario {
        link: vec![(Duration::ZERO, bps)],
        duration: 30 * S,
        ..Scenario::by_name("C").expect("C")
    };
    for start in starts() {
        let clean = rows(&link(100_000_000), model, &start, seeds);
        let mut bands = [const { Vec::new() }; 3];
        for quarter in 8..=24_u32 {
            let band = match quarter {
                ..12 => 0,
                12..18 => 1,
                _ => 2,
            };
            bands[band].extend(rows(&link(quarter * 250_000), model, &start, seeds));
        }
        let of = |f: fn(&Row) -> f64| -> [f64; 3] {
            [0, 1, 2].map(|i: usize| mean(bands[i].iter().map(f)))
        };
        let (dropped, stalls) = (of(|r| r.dropped), of(|r| r.stall));
        println!(
            "{:<13} | {:>9.1} | {:>8.1} |       {:>7.2} {:>8.2} {:>8.2} |        {:>7.2} {:>8.2} {:>8.2}",
            start.name,
            quantile(clean.iter().map(|r| r.at_4_5), 0.5),
            quantile(clean.iter().map(|r| r.settled), 0.5),
            dropped[0],
            dropped[1],
            dropped[2],
            stalls[0],
            stalls[1],
            stalls[2],
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |flag: &str| {
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1)
    };
    let seeds: u64 = value("--seeds").and_then(|v| v.parse().ok()).unwrap_or(200);
    let fill: Option<f64> = value("--fill").and_then(|v| v.parse().ok());
    let only = value("--link");
    let model = Model {
        ceiling_bps: CEILING,
        target_filled: fill.unwrap_or(Model::default().target_filled),
        qp_ceiling_bps: fill.map_or(Model::default().qp_ceiling_bps, |_| 0.0),
        ..Model::default()
    };
    if args.iter().any(|a| a == "--sweep") {
        return sweep(&model, seeds);
    }
    println!(
        "{seeds} seeds; the queue, the drop, the stalls (1 s or more) and the fps: first 20 s\n\
         link         start         | rate at s: med  p90 | 4.5M at s | target 0-10 s | queue ms: med  p90 | \
         drop %: mean  p90 | after 20 s | stall s: mean  p90 | fps  | decreases"
    );
    let wanted = |name: &str| only.is_none_or(|only| only.split(',').any(|o| o == name));
    for (name, scenario, one_way) in links().into_iter().filter(|l| wanted(l.0)) {
        for start in starts() {
            let model = Model { one_way, ..model };
            let rows = rows(&scenario, &model, &start, seeds);
            let of = |f: fn(&Row) -> f64| rows.iter().map(f);
            println!(
                "{name:<12} {:<13} |          {:>5.1} {:>4.1} | {:>9.1} | {:>13.2} |      {:>8.0} {:>4.0} | \
                 {:>12.2} {:>4.1} | {:>10.2} | {:>13.2} {:>4.1} | {:>4.1} | {:>4.1}",
                start.name,
                quantile(of(|r| r.settled), 0.5),
                quantile(of(|r| r.settled), 0.9),
                quantile(of(|r| r.at_4_5), 0.5),
                mean(of(|r| r.first_10)),
                quantile(of(|r| r.queue_ms), 0.5),
                quantile(of(|r| r.queue_ms), 0.9),
                mean(of(|r| r.dropped)),
                quantile(of(|r| r.dropped), 0.9),
                mean(of(|r| r.dropped_after)),
                mean(of(|r| r.stall)),
                quantile(of(|r| r.stall), 0.9),
                mean(of(|r| r.fps)),
                mean(of(|r| r.decreases)),
            );
        }
    }
}
