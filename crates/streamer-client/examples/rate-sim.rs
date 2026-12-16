//! The rate simulator (`streamer_client::rate_sim`) as a table: every scenario, the controller of
//! this build, no GPU and no network.
//!
//!   cargo run --release -p streamer-client --example rate-sim                 # the table
//!   cargo run --release -p streamer-client --example rate-sim -- --seeds 5    # 5 seeds each
//!   cargo run --release -p streamer-client --example rate-sim -- --trace A    # second by second
//!   cargo run --release -p streamer-client --example rate-sim -- --compare A <results dir>
//!
//! `--compare` puts a recorded netem run (its streamer.log, with the per-second "rate: signals:"
//! lines) beside the simulated one: target and RTT second by second, then the counts.

use std::time::Duration;
use streamer_client::rate_adapt::Tuning;
use streamer_client::rate_sim::{self, Current, Model, Outcome, Scenario, Summary};
use streamer_client::send_pacer::DEFAULT_PACER_FACTOR;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let seeds: u64 = value("--seeds").and_then(|v| v.parse().ok()).unwrap_or(1);
    let seed: u64 = value("--seed").and_then(|v| v.parse().ok()).unwrap_or(1);
    let model = Model::default();
    if let Some(name) = value("--trace") {
        let scenario = scenario(&name);
        let outcome = simulate(&scenario, &model, seed);
        print_trace(&outcome);
        print_nacks(&outcome);
        print_table(&[(summary(&scenario, &outcome, &model), seed)]);
        return;
    }
    if let Some(name) = value("--compare") {
        let dir = args
            .iter()
            .position(|a| a == "--compare")
            .and_then(|i| args.get(i + 2))
            .expect("--compare SCENARIO <results dir>");
        let scenario = scenario(&name);
        let outcome = simulate(&scenario, &model, seed);
        compare(&scenario, &outcome, &model, std::path::Path::new(dir));
        print_nacks(&outcome);
        return;
    }
    let mut rows = Vec::new();
    for scenario in Scenario::all() {
        for seed in 1..=seeds {
            let outcome = simulate(&scenario, &model, seed);
            rows.push((summary(&scenario, &outcome, &model), seed));
        }
    }
    print_table(&rows);
}

fn scenario(name: &str) -> Scenario {
    Scenario::by_name(name).unwrap_or_else(|| {
        let names: Vec<_> = Scenario::all().iter().map(|s| s.name).collect();
        panic!("no scenario {name}: {names:?}")
    })
}

fn simulate(scenario: &Scenario, model: &Model, seed: u64) -> Outcome {
    let mut control = Current::new(model.ceiling_bps, Tuning::default());
    rate_sim::run(scenario, &mut control, model, DEFAULT_PACER_FACTOR, seed)
}

fn summary(scenario: &Scenario, outcome: &Outcome, model: &Model) -> Summary {
    outcome.summary(model.ceiling_bps, rate_sim::link_drop(scenario))
}

fn kbit(bps: f64) -> String {
    format!("{:.0}", bps / 1000.0)
}

fn secs(d: Option<Duration>) -> String {
    d.map_or("-".to_owned(), |d| format!("{:.0}", d.as_secs_f64()))
}

fn print_table(rows: &[(Summary, u64)]) {
    println!(
        "scen seed | decr rev decr>20 | target>20 kbit/s | settled ceiling | q>80%>20 \
         drop% drop%>20 | deliv>20 | stalls stall_s after_adapt | PLI/min  fps | RTT low/high \
         | H overflow"
    );
    for (s, seed) in rows {
        println!(
            "{:<4} {:>4} | {:>4} {:>3} {:>7} | {:>7}-{:<7} | {:>7} {:>7} | {:>7.1}s {:>5.2} \
             {:>7.2} | {:>8} | {:>6} {:>7.1} {:>11.1} | {:>7.1} {:>4.1} | {:>4}/{:<4} | {}",
            s.scenario,
            seed,
            s.decreases,
            s.reversals,
            s.decreases_after_20,
            s.target_after_20.0 / 1000,
            s.target_after_20.1 / 1000,
            secs(s.settled_at),
            secs(s.ceiling_at),
            s.queue_over_80_after_20.as_secs_f64(),
            s.dropped_share * 100.0,
            s.dropped_share_after_20 * 100.0,
            kbit(s.delivered_after_20),
            s.stalls,
            s.stall_time.as_secs_f64(),
            s.stall_time_after_adaptation.as_secs_f64(),
            s.plis_per_minute,
            s.fps,
            s.rtt_low,
            s.rtt_high,
            s.overflow_after_drop
                .map_or("-".to_owned(), |d| format!("{:.1} s", d.as_secs_f64())),
        );
    }
}

fn print_trace(outcome: &Outcome) {
    println!("     t | target | RTT ms | sent  deliv kbit/s | queue max | enc skip dec | decr");
    for s in &outcome.seconds {
        println!(
            "{:>6.1} | {:>6} | {:>6} | {:>5} {:>6} | {:>8.0}% | {:>3} {:>4} {:>3} | {}",
            s.at.as_secs_f64(),
            s.target_bps / 1000,
            s.rtt
                .map_or("-".to_owned(), |r| format!("{:.0}", r.as_secs_f64() * 1e3)),
            kbit(s.sent_bps),
            kbit(s.delivered_bps),
            s.queue_max * 100.0,
            s.encoded,
            s.skipped,
            s.decoded,
            if s.decreased { "decrease" } else { "" },
        );
    }
}

/// What a recorded run's streamer.log says, second by second from its first signals line:
/// the applied target and the RTT of new reports.
struct Recorded {
    /// (seconds from the first signals line, RTT ms if a new report)
    signals: Vec<(f64, Option<f64>)>,
    /// (seconds, from kbit/s, to kbit/s)
    changes: Vec<(f64, u32, u32)>,
    start_kbit: u32,
}

fn read_recorded(dir: &std::path::Path) -> Recorded {
    let log = std::fs::read_to_string(dir.join("streamer.log")).expect("streamer.log");
    let mut t0 = None;
    let mut signals = Vec::new();
    let mut raw_changes = Vec::new();
    for line in log.lines() {
        let Some((stamp, rest)) = line.split_once(' ') else {
            continue;
        };
        let Ok(stamp) = stamp.parse::<f64>() else {
            continue;
        };
        if rest.starts_with("rate: signals:") {
            let t0 = *t0.get_or_insert(stamp);
            let field = |name: &str| {
                rest.split_whitespace()
                    .find_map(|f| f.strip_prefix(name))
                    .map(str::to_owned)
            };
            let report = field("report=").as_deref() == Some("1");
            let rtt = field("rtt_ms=")
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|_| report);
            signals.push((stamp - t0, rtt));
        } else if let Some(change) = rest.strip_prefix("rate: ")
            && let Some((from, tail)) = change.split_once(" → ")
            && let Some((to, _)) = tail.split_once(" kbit/s")
            && let (Ok(from), Ok(to)) = (from.parse::<u32>(), to.parse::<u32>())
        {
            raw_changes.push((stamp, from, to));
        }
    }
    let t0 = t0.expect("no 'rate: signals:' line: a recording from before 2026-12-15");
    // The target when the signals start: the last change before them
    let start_kbit = raw_changes
        .iter()
        .rfind(|&&(t, _, _)| t < t0)
        .map(|&(_, _, to)| to)
        .unwrap_or(0);
    let changes = raw_changes
        .into_iter()
        .filter(|&(t, _, _)| t >= t0)
        .map(|(t, a, b)| (t - t0, a, b))
        .collect();
    Recorded {
        signals,
        changes,
        start_kbit,
    }
}

fn compare(scenario: &Scenario, outcome: &Outcome, model: &Model, dir: &std::path::Path) {
    let real = read_recorded(dir);
    let real_target = |t: f64| {
        real.changes
            .iter()
            .rfind(|&&(at, _, _)| at <= t + 0.05)
            .map(|&(_, _, to)| to)
            .unwrap_or(real.start_kbit)
    };
    println!(
        "{} recorded ({}) | simulated, second by second from the first tick with the viewer",
        scenario.name,
        dir.display()
    );
    println!("     t | real target  RTT ms | sim target  RTT ms");
    let n = real.signals.len().max(outcome.seconds.len());
    for i in 0..n {
        let r = real.signals.get(i);
        let s = outcome.seconds.get(i);
        let rtt = |v: Option<f64>| v.map_or("-".to_owned(), |v| format!("{v:.0}"));
        println!(
            "{:>6} | {:>11} {:>7} | {:>10} {:>7}",
            i,
            r.map_or(String::new(), |&(t, _)| real_target(t).to_string()),
            r.map_or(String::new(), |&(_, v)| rtt(v)),
            s.map_or(String::new(), |s| (s.target_bps / 1000).to_string()),
            s.map_or(String::new(), |s| rtt(s.rtt.map(|r| r.as_secs_f64() * 1e3))),
        );
    }
    // The same counts on both sides
    let duration = real
        .signals
        .last()
        .map_or(0.0, |&(t, _)| t)
        .min(outcome.duration.as_secs_f64());
    let real_decreases: Vec<f64> = real
        .changes
        .iter()
        .filter(|&&(t, a, b)| b < a && t <= duration)
        .map(|&(t, _, _)| t)
        .collect();
    let sim = summary(scenario, outcome, model);
    let real_rtts: Vec<f64> = real.signals.iter().filter_map(|&(_, r)| r).collect();
    let lowest = real_rtts.iter().copied().fold(f64::INFINITY, f64::min);
    let real_targets: Vec<u32> = real
        .signals
        .iter()
        .filter(|&&(t, _)| t >= 12.0)
        .map(|&(t, _)| real_target(t))
        .collect();
    let sim_targets: Vec<u32> = outcome
        .seconds
        .iter()
        .filter(|s| s.at.as_secs_f64() >= 12.0)
        .map(|s| s.target_bps / 1000)
        .collect();
    let range = |v: &[u32]| {
        format!(
            "{}-{}",
            v.iter().min().unwrap_or(&0),
            v.iter().max().unwrap_or(&0)
        )
    };
    println!("\nover {duration:.0} s            | recorded | simulated");
    println!(
        "decreases                | {:>8} | {:>9}",
        real_decreases.len(),
        sim.decreases
    );
    println!(
        "seconds between decreases| {:>8} | {:>9}",
        gaps(&real_decreases),
        gaps(
            &outcome
                .changes
                .iter()
                .filter(|&&(_, a, b)| b < a)
                .map(|&(t, _, _)| t.as_secs_f64())
                .collect::<Vec<_>>()
        )
    );
    println!(
        "target from 12 s, kbit/s | {:>8} | {:>9}",
        range(&real_targets),
        range(&sim_targets)
    );
    println!(
        "RTTs <base+50 / >=+300   | {:>3}/{:<4} | {:>4}/{:<4}",
        real_rtts.iter().filter(|&&r| r < lowest + 50.0).count(),
        real_rtts.iter().filter(|&&r| r >= lowest + 300.0).count(),
        sim.rtt_low,
        sim.rtt_high
    );
    println!(
        "simulated: {:.1} fps, {:.1} PLI/min, stalls >= 1 s {:.1} s ({:.1} s after adaptation)",
        sim.fps,
        sim.plis_per_minute,
        sim.stall_time.as_secs_f64(),
        sim.stall_time_after_adaptation.as_secs_f64()
    );
    if let Ok(text) = std::fs::read_to_string(dir.join("summary.txt")) {
        for line in text
            .lines()
            .filter(|l| l.contains("PLIs/min") || l.trim_start().starts_with("picture:"))
        {
            println!("recorded: {}", line.trim());
        }
    }
}

/// The gaps between successive times, as "a b c".
fn gaps(times: &[f64]) -> String {
    times
        .windows(2)
        .map(|w| format!("{:.0}", w[1] - w[0]))
        .collect::<Vec<_>>()
        .join(" ")
}

fn print_nacks(o: &Outcome) {
    println!(
        "simulated: NACKs asking {} packets, {} unique ({:.1}% of {} sent), {} resent; not \
         resent: {} too old, {} before the keyframe, {} too soon, {} over budget; never \
         received {}; {} IDRs, {} PLIs",
        o.asked,
        o.asked_unique,
        o.asked_unique as f64 * 100.0 / o.packets_sent.max(1) as f64,
        o.packets_sent,
        o.resends,
        o.denied[0],
        o.denied[1],
        o.denied[2],
        o.denied[3],
        o.packets_never_received,
        o.idrs,
        o.plis
    );
}
