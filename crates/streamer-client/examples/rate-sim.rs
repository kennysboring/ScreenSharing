//! The rate simulator (`streamer_client::rate_sim`) as a table: every scenario, this build's
//! controller as at the previous item and now, no GPU and no network.
//!
//!   cargo run --release -p streamer-client --example rate-sim                 # the table
//!   cargo run --release -p streamer-client --example rate-sim -- --seeds 5    # 5 seeds each
//!   cargo run --release -p streamer-client --example rate-sim -- --trace A    # second by second
//!   cargo run --release -p streamer-client --example rate-sim -- --compare A <results dir>
//!
//! The table puts `prev` (this build's as at item 52, `Tuning::item_52`) and `now` (this build's) side by side; then the links without a
//! rate limit, items 44's criteria (the stalls against 7490a6f's, recorded:
//! `rate_sim::RECORDED_7490A6F_STALLS`; that controller left in item 49) and 45's, and every
//! scenario and seed where `now` is worse than `prev`.
//! `--per-seed` adds a row per seed. `--startup` compares item 46's candidates for the start.
//!
//! `--trace` and `--compare` run this build's controller, or `prev` with `--prev`.
//! `--criteria` has every criterion of items 44 and 45 over 20 seeds (E too) and what fails.
//! `--item-51` checks the IDR before the browser's PLI (item 51): its criteria, every IDR it
//! asked for with what the browser was at, and A with and without it.
//! `--loss-threshold` sweeps that rule's loss (5, 7 and 10%) over 200 seeds of every scenario,
//! branch (a) alone. `--union` puts the rule as it is, (a) or (c), beside (a) alone and no rule
//! over 200 seeds, with the triggers of each branch.
//! `--resend-hold` evaluates holding a NACK's answer (item 48).
//! `--wifi` puts this build beside the ones before the first Wi-Fi session with a phone
//! (`Tuning::before_wifi`, `Model::before_wifi`) and before the second (`first`:
//! `Tuning::before_wifi_2`), 200 seeds: scenarios W and W2 (those sessions) and every
//! netem one, with a report a second and with the phone's five, A and E2 also for 4 minutes.
//! `--model-before-52`, with any of these, is the model without item 52's corrections.
//! `--ideal-ticks` puts the controller's ticks exactly 1 s apart (items 39-40); by default
//! they are 20 ms early or late at most, as the serve loop's are on average. `--j-bad X`
//! runs J with X (0..1) lost in the Gilbert-Elliott bad state instead of 0.7. With more than
//! one seed, a second table for the links without a rate limit (I1, I2, J): the decreases by
//! signal, those without NACKs for 2% at the last two reports, the RTT's spread, the NACKs,
//! and the goodput (each packet once).
//! `--boost-always` lets keyframes pass at the pacer's boost whatever the RTT (this build's
//! controller without its item 40 d).
//! `--compare` puts a recorded netem run (its streamer.log, with the per-second "rate: signals:"
//! lines) beside the simulated one: target and RTT second by second, then the counts.

use std::time::Duration;
use streamer_client::proactive_idr::{Branch, Rule};
use streamer_client::rate_adapt::Tuning;
use streamer_client::rate_sim::{
    self, Control, Current, Model, Outcome, ResendHold, Scenario, Summary, TickOutcome,
};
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
    // `--ideal-ticks`: the controller's ticks exactly 1 s apart (the simulator of items 39-40)
    let model = if args.iter().any(|a| a == "--ideal-ticks") {
        Model {
            tick_jitter: Duration::ZERO,
            wake_lateness: Duration::ZERO,
            ..Model::default()
        }
    } else {
        Model::default()
    };
    let model = if args.iter().any(|a| a == "--model-before-52") {
        model.before_item_52()
    } else {
        model
    };
    // Item 46's start, for `--trace`: `--grace S` (a session counts in the backpressure for its
    // first S seconds without a report), `--first-exempt` (the first IDR starts no 1 s gap)
    let model = Model {
        pressure_grace: value("--grace")
            .and_then(|v| v.parse::<f64>().ok())
            .map_or(model.pressure_grace, Duration::from_secs_f64),
        first_idr_exempt: model.first_idr_exempt || args.iter().any(|a| a == "--first-exempt"),
        ..model
    };
    let ctl = if args.iter().any(|a| a == "--prev") {
        Ctl::Prev
    } else {
        Ctl::Now
    };
    if let Some(name) = value("--trace") {
        let scenario = scenario(&name);
        let outcome = simulate(&scenario, &model, seed, ctl);
        print_trace(&outcome);
        print_nacks(&outcome);
        let s = summary(&scenario, &outcome, &model);
        let stalls: Vec<String> = s
            .stall_list
            .iter()
            .map(|(at, l)| format!("{:.1} s for {:.1} s", at.as_secs_f64(), l.as_secs_f64()))
            .collect();
        let stalls = if stalls.is_empty() {
            "none".to_owned()
        } else {
            stalls.join(", ")
        };
        println!("stalls of 1 s or more: {stalls}");
        let fell: Vec<String> = outcome
            .fell_behind
            .iter()
            .map(|(at, waited)| {
                format!(
                    "{:.2} s (waited {} ms)",
                    at.as_secs_f64(),
                    waited.as_millis()
                )
            })
            .collect();
        println!(
            "drop-until-SPS: {}; first picture at {}",
            if fell.is_empty() {
                "none".to_owned()
            } else {
                fell.join(", ")
            },
            outcome
                .first_picture
                .map_or("-".to_owned(), |t| format!("{:.2} s", t.as_secs_f64()))
        );
        let waits: Vec<String> = outcome
            .idr_waits
            .iter()
            .filter(|(at, _)| *at < Duration::from_secs(5))
            .map(|(at, done)| {
                format!(
                    "{:.2} -> {:.2} s (+{} ms)",
                    at.as_secs_f64(),
                    done.as_secs_f64(),
                    done.saturating_sub(*at).as_millis()
                )
            })
            .collect();
        let early_plis: Vec<String> = outcome
            .idr_packets_without_sps
            .iter()
            .map(|t| format!("{:.2}", t.as_secs_f64()))
            .collect();
        println!(
            "IDR requests in the first 5 s: {}; IDR packets dropped for want of SPS/PPS at s: {}",
            waits.join(", "),
            if early_plis.is_empty() {
                "none".to_owned()
            } else {
                early_plis.join(" ")
            }
        );
        print_table(&[(s, seed, ctl.label())]);
        return;
    }
    if args.iter().any(|a| a == "--criteria") {
        let seeds = if seeds == 1 { 20 } else { seeds };
        criteria(&model, seeds);
        failures(&model, seeds);
        return;
    }
    if args.iter().any(|a| a == "--item-51") {
        item_51(&model, if seeds == 1 { 20 } else { seeds });
        return;
    }
    if args.iter().any(|a| a == "--wifi") {
        wifi(&model, if seeds == 1 { 200 } else { seeds });
        return;
    }
    if args.iter().any(|a| a == "--union") {
        union(&model, if seeds == 1 { 200 } else { seeds });
        return;
    }
    if args.iter().any(|a| a == "--loss-threshold") {
        loss_thresholds(&model, if seeds == 1 { 200 } else { seeds });
        return;
    }
    if args.iter().any(|a| a == "--resend-hold") {
        resend_holds(&model, seeds.max(10));
        return;
    }
    if args.iter().any(|a| a == "--startup") {
        startup_candidates(&model, seeds.max(10));
        return;
    }
    if let Some(name) = value("--compare") {
        let dir = args
            .iter()
            .position(|a| a == "--compare")
            .and_then(|i| args.get(i + 2))
            .expect("--compare SCENARIO <results dir>");
        let scenario = scenario(&name);
        let outcome = simulate(&scenario, &model, seed, ctl);
        compare(&scenario, &outcome, &model, std::path::Path::new(dir));
        print_nacks(&outcome);
        return;
    }
    // `--j-bad X`: J's loss in the bad state (the harness's line reads 70%)
    let j_bad: Option<f64> = value("--j-bad").and_then(|v| v.parse().ok());
    let mut rows = Vec::new();
    for scenario in Scenario::all() {
        let scenario = match j_bad {
            Some(bad) if scenario.name == "J" => Scenario::j(bad),
            _ => scenario,
        };
        for ctl in [Ctl::Prev, Ctl::Now] {
            for seed in 1..=seeds {
                let outcome = simulate(&scenario, &model, seed, ctl);
                rows.push((summary(&scenario, &outcome, &model), seed, ctl.label()));
            }
        }
    }
    if args.iter().any(|a| a == "--per-seed") || seeds == 1 {
        print_table(&rows);
        println!();
    }
    print_aggregate(&rows, seeds);
    println!();
    print_links(&rows, seeds);
    println!();
    print_criteria(&rows);
    println!();
    print_item_45(&rows);
    println!();
    print_worse(&rows);
}

/// Which controller: this build's without the IDR before the PLI, as at item 50, as at item 52
/// (the IDR only at a loss of 10%, the climb stopped only by an RTT 50 ms over), or now.
#[derive(Debug, Clone, Copy)]
enum Ctl {
    Without,
    Prev,
    Now,
}

impl Ctl {
    fn label(self) -> &'static str {
        match self {
            Ctl::Without => "w/o",
            Ctl::Prev => "prev",
            Ctl::Now => "now",
        }
    }

    /// This build's tuning for it (`--boost-always`: keyframes at the boost whatever the RTT).
    fn tuning(self) -> Tuning {
        Tuning {
            boost_needs_clean_rtt: !std::env::args().any(|a| a == "--boost-always"),
            ..match self {
                Ctl::Without => Tuning::item_50(),
                Ctl::Prev => Tuning::item_52(),
                Ctl::Now => Tuning::default(),
            }
        }
    }
}

/// `--wifi`: the mean, the worst tenth and the worst seed, before the Wi-Fi changes, with those of
/// the first session, and now.
fn wifi(model: &Model, seeds: u64) {
    println!(
        "{seeds} seeds; 5: five reports a second; L: 240 s; each: mean, worst tenth, worst\n\
         scenario      | target >20 s, Mbit/s | stalls >= 1 s, s | dropped, %       | decreases, \
         undone, probes, passed"
    );
    let long = |name: &str| Scenario {
        duration: Duration::from_secs(240),
        ..scenario(name)
    };
    let mut scenarios = vec![
        ("W".to_owned(), Scenario::wifi()),
        ("W2".to_owned(), Scenario::wifi_2()),
    ];
    for name in ["A", "C", "E2", "F", "G", "H", "I1", "J"] {
        scenarios.push((name.to_owned(), scenario(name)));
    }
    for name in ["A", "E2"] {
        scenarios.push((format!("{name} L"), long(name)));
    }
    let builds = [
        ("before", Tuning::before_wifi(), model.before_wifi()),
        ("first", Tuning::before_wifi_2(), *model),
        ("now", Tuning::default(), *model),
    ];
    for (name, scenario) in &scenarios {
        for (cadence, five) in [(" ", false), ("5", true)] {
            for (label, tuning, model) in &builds {
                let model = if five {
                    model.five_reports_a_second()
                } else {
                    *model
                };
                let one = |seed: u64| {
                    let mut control = Current::new(model.ceiling_bps, *tuning);
                    let outcome =
                        rate_sim::run(scenario, &mut control, &model, DEFAULT_PACER_FACTOR, seed);
                    let summary = summary(scenario, &outcome, &model);
                    (outcome, summary)
                };
                let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
                let runs: Vec<(Outcome, Summary)> = std::thread::scope(|scope| {
                    let one = &one;
                    let each: Vec<_> = (1..=cores)
                        .map(|first| {
                            scope.spawn(move || {
                                let mine = (first..=seeds).step_by(cores as usize);
                                mine.map(one).collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    each.into_iter()
                        .flat_map(|h| h.join().expect("a run"))
                        .collect()
                });
                let mean = |f: &dyn Fn(&(Outcome, Summary)) -> f64| {
                    runs.iter().map(f).sum::<f64>() / runs.len() as f64
                };
                // The mean, the value a tenth of the seeds is worse than, the worst
                let spread = |f: &dyn Fn(&(Outcome, Summary)) -> f64, high_is_worse: bool| {
                    let mut v: Vec<f64> = runs.iter().map(f).collect();
                    v.sort_by(f64::total_cmp);
                    if !high_is_worse {
                        v.reverse();
                    }
                    let tenth = ((v.len() - 1) as f64 * 0.9).round() as usize;
                    (mean(f), v[tenth], v[v.len() - 1])
                };
                let target = spread(
                    &|(o, _)| {
                        let after = o.seconds.iter().filter(|s| s.at > Duration::from_secs(20));
                        let targets: Vec<f64> = after.map(|s| f64::from(s.target_bps)).collect();
                        targets.iter().sum::<f64>() / targets.len().max(1) as f64 / 1e6
                    },
                    false,
                );
                let stalls = spread(&|(_, s)| s.stall_time.as_secs_f64(), true);
                let drops = spread(&|(_, s)| s.dropped_share * 100.0, true);
                let count = |f: &dyn Fn(&rate_sim::Second) -> bool| {
                    mean(&|(o, _)| o.seconds.iter().filter(|s| f(s)).count() as f64)
                };
                println!(
                    "{name:4}{cadence} {label:7} | {:5.2} {:5.2} {:5.2}    | {:4.2} {:4.1} {:4.1}   | \
                     {:5.3} {:5.2} {:4.2} | {:.2} {:.2} {:.2} {:.2}",
                    target.0,
                    target.1,
                    target.2,
                    stalls.0,
                    stalls.1,
                    stalls.2,
                    drops.0,
                    drops.1,
                    drops.2,
                    count(&|s| s.decreased),
                    count(&|s| s.note == "decrease undone"),
                    count(&|s| s.probe == Some("start")),
                    count(&|s| s.probe == Some("pass")),
                );
            }
        }
    }
}

/// Item 44's criteria, over every seed, `prev` and `now` (the stall one against 7490a6f's
/// seed by seed, recorded: `rate_sim::RECORDED_7490A6F_STALLS`, seeds 1-20): from 20 s on the queue over 80% at most 2% of the time (H: at most 4 s per fall of the link's rate); under 1% of the
/// bytes dropped; stalls at most 7490a6f's + 1 s; at most one failed probe in 15 s; H back to
/// 3.5 Mbit/s within 60 s of the link's return; J never at the floor 20 s after a decrease.
fn print_criteria(rows: &[(Summary, u64, &str)]) {
    println!(
        "item 44 criteria, worst over the seeds (scenarios A E2 C F H I1 I2 J)\n\
         ctl  | q>80%>20 share (H's, s per fall) | drop% | stall over 7490a6f's +1 s | failed probes /15 s | H \
         recovery s, seed by seed | J at floor s"
    );
    let scenarios = ["A", "E2", "C", "F", "H", "I1", "I2", "J"];
    for label in ["prev", "now"] {
        let mine: Vec<&(Summary, u64, &str)> = rows
            .iter()
            .filter(|(s, _, l)| *l == label && scenarios.contains(&s.scenario))
            .collect();
        let per_fall = mine.iter().filter_map(|(s, _, _)| s.queue_over_80_per_fall);
        let per_fall = per_fall.max().unwrap_or_default().as_secs_f64();
        let queue_share = mine
            .iter()
            .filter(|(s, _, _)| s.queue_over_80_per_fall.is_none())
            .map(|(s, _, _)| {
                let after_20 = s.duration.saturating_sub(Duration::from_secs(20));
                s.queue_over_80_after_20.as_secs_f64() / after_20.as_secs_f64().max(1.0)
            })
            .fold(0.0, f64::max);
        let (drop_worst, drop_at) = mine
            .iter()
            .map(|(s, seed, _)| (s.dropped_share, format!("{} {seed}", s.scenario)))
            .fold((0.0, String::new()), |a, b| if b.0 > a.0 { b } else { a });
        let stall_over: Vec<String> = mine
            .iter()
            .filter_map(|(s, seed, _)| {
                let frozen = rate_sim::recorded_7490a6f_stall(s.scenario, *seed)?;
                let excess = s.stall_time.as_secs_f64() - frozen.as_secs_f64();
                (excess > 1.0).then(|| format!("{} {seed} +{excess:.1}", s.scenario))
            })
            .collect();
        let failures = mine
            .iter()
            .map(|(s, _, _)| s.probe_failures_in_15_s)
            .max()
            .unwrap_or(0);
        let recovery: Vec<Option<Duration>> = mine
            .iter()
            .filter(|(s, _, _)| s.scenario == "H")
            .map(|(s, _, _)| s.recovery)
            .collect();
        let recovery = recovery
            .iter()
            .map(|r| r.map_or("-".to_owned(), |d| format!("{:.0}", d.as_secs_f64())))
            .collect::<Vec<_>>()
            .join(" ");
        let j_floor = mine
            .iter()
            .filter(|(s, _, _)| s.scenario == "J")
            .map(|(s, _, _)| s.floor_after_decrease.as_secs_f64())
            .fold(0.0, f64::max);
        println!(
            "{label:<4} | {:>13.1}% ({per_fall:>4.1} s)          | {:>5.2} ({drop_at}) | {} | {:>19} | {:>10} | {:>4.1}",
            queue_share * 100.0,
            drop_worst * 100.0,
            if stall_over.is_empty() {
                "none".to_owned()
            } else {
                stall_over.join(", ")
            },
            failures,
            recovery,
            j_floor,
        );
    }
}

/// Item 45's criteria, `prev` and `now`, seed by seed: I1 with no decrease and 3.5 Mbit/s of
/// goodput from 20 s on; A and E2 decreasing within 3 s of the buffer's first drop. And the
/// resends: in all, and of packets whose original arrived anyway.
fn print_item_45(rows: &[(Summary, u64, &str)]) {
    println!(
        "item 45 criteria, seed by seed\n\
         ctl  | I1 decreases | I1 goodput>20 kbit/s (lowest) | A first drop -> decrease s | E2 \
         first drop -> decrease s | I1 resent kbit/s (useless)"
    );
    let secs =
        |d: Option<Duration>| d.map_or("-".to_owned(), |d| format!("{:.1}", d.as_secs_f64()));
    for label in ["prev", "now"] {
        let of = |name: &str| -> Vec<&Summary> {
            rows.iter()
                .filter(|(s, _, l)| *l == label && s.scenario == name)
                .map(|(s, _, _)| s)
                .collect()
        };
        let i1 = of("I1");
        let reaction = |name: &str| {
            of(name)
                .iter()
                .map(|s| secs(s.overflow_reaction))
                .collect::<Vec<_>>()
                .join(" ")
        };
        println!(
            "{label:<4} | {:>12} | {:>29.0} | {} | {} | {:.0} ({:.0})",
            i1.iter().map(|s| s.decreases).sum::<usize>(),
            i1.iter()
                .map(|s| s.goodput_after_20 / 1000.0)
                .fold(f64::INFINITY, f64::min),
            reaction("A"),
            reaction("E2"),
            i1.iter().map(|s| s.resent_bps / 1000.0).sum::<f64>() / i1.len().max(1) as f64,
            i1.iter()
                .map(|s| s.useless_resent_bps / 1000.0)
                .sum::<f64>()
                / i1.len().max(1) as f64,
        );
    }
}

/// Every scenario and seed where `now` is worse than `prev` (tolerances: drop +0.05 points,
/// stalls +0.5 s, goodput from 20 s -2%, queue over 80% from 20 s +0.5 s, PLI +0.5/min, fps
/// -0.5, decreases +1).
fn print_worse(rows: &[(Summary, u64, &str)]) {
    println!("now worse than prev, scenario by scenario and seed by seed:");
    let mut any = false;
    for (s, seed, label) in rows {
        if *label != "now" {
            continue;
        }
        let Some((p, _, _)) = rows
            .iter()
            .find(|(p, ps, pl)| *pl == "prev" && p.scenario == s.scenario && ps == seed)
        else {
            continue;
        };
        let mut worse = Vec::new();
        if s.dropped_share > p.dropped_share + 0.0005 {
            worse.push(format!(
                "drop {:.2} -> {:.2}%",
                p.dropped_share * 100.0,
                s.dropped_share * 100.0
            ));
        }
        if s.stall_time > p.stall_time + Duration::from_millis(500) {
            worse.push(format!(
                "stalls {:.1} -> {:.1} s",
                p.stall_time.as_secs_f64(),
                s.stall_time.as_secs_f64()
            ));
        }
        if s.goodput_after_20 < p.goodput_after_20 * 0.98 {
            worse.push(format!(
                "goodput>20 {:.0} -> {:.0} kbit/s",
                p.goodput_after_20 / 1000.0,
                s.goodput_after_20 / 1000.0
            ));
        }
        if s.queue_over_80_after_20 > p.queue_over_80_after_20 + Duration::from_millis(500) {
            worse.push(format!(
                "q>80%>20 {:.1} -> {:.1} s",
                p.queue_over_80_after_20.as_secs_f64(),
                s.queue_over_80_after_20.as_secs_f64()
            ));
        }
        if s.plis_per_minute > p.plis_per_minute + 0.5 {
            worse.push(format!(
                "PLI {:.1} -> {:.1}/min",
                p.plis_per_minute, s.plis_per_minute
            ));
        }
        if s.fps < p.fps - 0.5 {
            worse.push(format!("fps {:.1} -> {:.1}", p.fps, s.fps));
        }
        if s.decreases > p.decreases + 1 {
            worse.push(format!("decreases {} -> {}", p.decreases, s.decreases));
        }
        if !worse.is_empty() {
            any = true;
            println!("  {} seed {seed}: {}", s.scenario, worse.join("; "));
        }
    }
    if !any {
        println!("  none");
    }
}

/// The links without a rate limit (I1, I2, J), over the seeds: what the decreases came from,
/// the RTT's and the NACKs' range, and what the viewer got.
fn print_links(rows: &[(Summary, u64, &str)], seeds: u64) {
    println!(
        "links without a rate limit, over {seeds} seeds: worst (mean)\n\
         scen ctl     | decr  rev(max) | decreases by signal (all seeds) | w/o NACK>=2% x2 | RTT \
         spread ms | NACK% run, 2 s max | drop% | stall s | goodput>20 kbit/s | target>20 | fps"
    );
    let mut keys: Vec<(&str, &str)> = rows
        .iter()
        .filter(|(s, _, _)| ["I1", "I2", "J"].contains(&s.scenario))
        .map(|(s, _, l)| (s.scenario, *l))
        .collect();
    keys.dedup();
    for (scenario, label) in keys {
        let group: Vec<&Summary> = rows
            .iter()
            .filter(|(s, _, l)| s.scenario == scenario && *l == label)
            .map(|(s, _, _)| s)
            .collect();
        let n = group.len() as f64;
        let mean = |f: &dyn Fn(&Summary) -> f64| group.iter().map(|s| f(s)).sum::<f64>() / n;
        let max = |f: &dyn Fn(&Summary) -> f64| group.iter().map(|s| f(s)).fold(0.0, f64::max);
        let min =
            |f: &dyn Fn(&Summary) -> f64| group.iter().map(|s| f(s)).fold(f64::INFINITY, f64::min);
        let mut signals = std::collections::BTreeMap::new();
        for s in &group {
            for (kind, count) in &s.decrease_signals {
                *signals.entry(*kind).or_insert(0) += count;
            }
        }
        let signals = if signals.is_empty() {
            "-".to_owned()
        } else {
            signals
                .iter()
                .map(|(k, c)| format!("{k} {c}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!(
            "{:<4} {:<7} | {:>4.1} {:>4.0}     | {:<31} | {:>15.0} | {:>6.0} ({:>3.0}) | {:>5.2} \
             {:>5.2} ({:>4.1}) | {:>5.2} | {:>3.1} ({:>3.1}) | {:>8.0} ({:>5.0}) | {:>4}-{:<4} \
             | {:>4.1}",
            scenario,
            label,
            mean(&|s| s.decreases as f64),
            max(&|s| s.reversals as f64),
            signals,
            max(&|s| s.decreases_without_nacks as f64),
            max(&|s| s.rtt_spread.as_secs_f64() * 1e3),
            mean(&|s| s.rtt_spread.as_secs_f64() * 1e3),
            max(&|s| s.nack_share * 100.0),
            max(&|s| s.nack_window_max * 100.0),
            mean(&|s| s.nack_share * 100.0),
            max(&|s| s.dropped_share * 100.0),
            max(&|s| s.stall_time.as_secs_f64()),
            mean(&|s| s.stall_time.as_secs_f64()),
            mean(&|s| s.goodput_after_20 / 1000.0),
            min(&|s| s.goodput_after_20 / 1000.0),
            group.iter().map(|s| s.target_after_20.0).min().unwrap_or(0) / 1000,
            group.iter().map(|s| s.target_after_20.1).max().unwrap_or(0) / 1000,
            mean(&|s| s.fps),
        );
    }
}

/// Per scenario and controller, over the seeds: the worst for the criteria, the mean for the
/// rest.
fn print_aggregate(rows: &[(Summary, u64, &str)], seeds: u64) {
    println!(
        "over {seeds} seeds: worst (mean)\n\
         scen ctl     | decr  rev(max) | target>20 kbit/s | ceiling s | q>80%>20 s | drop% all \
         >20 | deliv>20 | stall s  after | PLI/min |  fps | H overflow s | gap min, climb max s"
    );
    let mut keys: Vec<(&str, &str)> = rows.iter().map(|(s, _, l)| (s.scenario, *l)).collect();
    keys.dedup();
    for (scenario, label) in keys {
        let group: Vec<&Summary> = rows
            .iter()
            .filter(|(s, _, l)| s.scenario == scenario && *l == label)
            .map(|(s, _, _)| s)
            .collect();
        let n = group.len() as f64;
        let mean = |f: &dyn Fn(&Summary) -> f64| group.iter().map(|s| f(s)).sum::<f64>() / n;
        let max = |f: &dyn Fn(&Summary) -> f64| group.iter().map(|s| f(s)).fold(0.0, f64::max);
        let ceiling: Vec<f64> = group
            .iter()
            .map(|s| s.ceiling_at.map_or(f64::NAN, |d| d.as_secs_f64()))
            .collect();
        let gaps = format!(
            "{} {}",
            group
                .iter()
                .filter_map(|s| s.shortest_gap)
                .min()
                .map_or("-".to_owned(), |d| format!("{:.2}", d.as_secs_f64())),
            group
                .iter()
                .filter_map(|s| s.climb_gap)
                .max()
                .map_or("-".to_owned(), |d| format!("{:.2}", d.as_secs_f64())),
        );
        println!(
            "{:<4} {:<7} | {:>4.1} {:>4.0}     | {:>7}-{:<7}  | {:>9} | {:>9.1} | {:>4.2} {:>4.2} \
             | {:>8.0} | {:>5.1} {:>6.1} | {:>7.1} | {:>4.1} | {:>12} | {}",
            scenario,
            label,
            mean(&|s| s.decreases as f64),
            max(&|s| s.reversals as f64),
            group.iter().map(|s| s.target_after_20.0).min().unwrap_or(0) / 1000,
            group.iter().map(|s| s.target_after_20.1).max().unwrap_or(0) / 1000,
            if ceiling.iter().any(|c| c.is_nan()) {
                "-".to_owned()
            } else {
                format!("{:.1}", ceiling.iter().copied().fold(0.0, f64::max))
            },
            max(&|s| s.queue_over_80_after_20.as_secs_f64()),
            max(&|s| s.dropped_share * 100.0),
            max(&|s| s.dropped_share_after_20 * 100.0),
            mean(&|s| s.delivered_after_20 / 1000.0),
            mean(&|s| s.stall_time.as_secs_f64()),
            mean(&|s| s.stall_time_after_adaptation.as_secs_f64()),
            mean(&|s| s.plis_per_minute),
            mean(&|s| s.fps),
            group
                .iter()
                .filter_map(|s| s.overflow_after_drop)
                .map(|d| d.as_secs_f64())
                .reduce(f64::max)
                .map_or("-".to_owned(), |d| format!("{d:.1}")),
            gaps,
        );
    }
}

fn scenario(name: &str) -> Scenario {
    Scenario::by_name(name).unwrap_or_else(|| {
        let names: Vec<_> = Scenario::all().iter().map(|s| s.name).collect();
        panic!("no scenario {name}: {names:?}")
    })
}

/// Item 46's candidates for the start, alone and together, against the start as at item 45:
/// (1) a session counts in the backpressure for its first 5 s without a receiver report;
/// (2) no keyframe boost before the first RTT; (3) the first IDR does not start the 1 s between
/// forced IDRs. Per scenario, over the seeds: seeds with a drop-until-SPS in the first 5 s,
/// the longest startup stall, the first picture (latest and mean), PLIs (mean), and the whole
/// run's drop%, stall seconds and goodput from 20 s.
fn startup_candidates(model: &Model, seeds: u64) {
    // (label, grace, no boost before the first RTT, first IDR exempt, early PLI as a join)
    let candidates: [(&str, bool, bool, bool, bool); 12] = [
        ("item 45", false, false, false, false),
        ("1 grace", true, false, false, false),
        ("2 boost", false, true, false, false),
        ("3a first", false, false, true, false),
        ("3b join", false, false, false, true),
        ("3a+3b", false, false, true, true),
        ("1+2", true, true, false, false),
        ("1+3a", true, false, true, false),
        ("1+3b", true, false, false, true),
        ("1+3a+3b", true, false, true, true),
        ("2+3a+3b", false, true, true, true),
        ("all", true, true, true, true),
    ];
    println!(
        "item 46 startup candidates, {seeds} seeds\n\
         scen cand     | drop<5s seeds | stall<3s max (mean) | freeze max (mean) s | first \
         picture max (mean) s | PLIs | drop% | stall s | goodput>20"
    );
    for name in ["C", "A", "E2", "G", "I1", "H", "J", "E", "F", "I2"] {
        let scenario = scenario(name);
        for (label, grace, boost, first, join) in candidates {
            let model = Model {
                pressure_grace: if grace {
                    Duration::from_secs(5)
                } else {
                    Duration::ZERO
                },
                first_idr_exempt: first,
                no_boost_before_rtt: boost,
                early_pli_as_join: if join {
                    Duration::from_secs(2)
                } else {
                    Duration::ZERO
                },
                ..*model
            };
            let tuning = Tuning::default();
            let summaries: Vec<Summary> = (1..=seeds)
                .map(|seed| {
                    let mut control = Current::new(model.ceiling_bps, tuning);
                    let outcome =
                        rate_sim::run(&scenario, &mut control, &model, DEFAULT_PACER_FACTOR, seed);
                    summary(&scenario, &outcome, &model)
                })
                .collect();
            let n = summaries.len() as f64;
            let mean = |f: &dyn Fn(&Summary) -> f64| summaries.iter().map(f).sum::<f64>() / n;
            let max = |f: &dyn Fn(&Summary) -> f64| summaries.iter().map(f).fold(0.0, f64::max);
            let first_picture =
                |s: &Summary| s.first_picture.map_or(f64::INFINITY, |t| t.as_secs_f64());
            println!(
                "{name:<4} {label:<8} | {:>13} | {:>8.1} ({:.2}) {:>4} | {:>8.2} ({:.2}) {:>4} | {:>8.2} ({:.2}) {:>6} | {:>4.1} | {:>5.2} | {:>7.1} | {:>6.0}",
                summaries
                    .iter()
                    .filter(|s| s.drops_until_sps_first_5 > 0)
                    .count(),
                max(&|s| s.startup_stall.as_secs_f64()),
                mean(&|s| s.startup_stall.as_secs_f64()),
                "",
                max(&|s| s.startup_freeze.as_secs_f64()),
                mean(&|s| s.startup_freeze.as_secs_f64()),
                "",
                max(&first_picture),
                mean(&first_picture),
                "",
                mean(&|s| s.plis_per_minute * s.duration.as_secs_f64() / 60.0),
                max(&|s| s.dropped_share * 100.0),
                max(&|s| s.stall_time.as_secs_f64()),
                mean(&|s| s.goodput_after_20 / 1000.0),
            );
        }
    }
}

/// `f` for each seed from 1, in order, on as many threads as the machine has cores.
fn each_seed<T: Send>(seeds: u64, f: impl Fn(u64) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
    let mut runs: Vec<(u64, T)> = std::thread::scope(|scope| {
        let f = &f;
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    let mine = (1..=seeds).filter(|seed| seed % threads == t);
                    mine.map(|seed| (seed, f(seed))).collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("a run"))
            .collect()
    });
    runs.sort_by_key(|&(seed, _)| seed);
    runs.into_iter().map(|(_, run)| run).collect()
}

/// The nearest-rank quantile (the 18th of 20 for 0.9); the median of an even count is the middle
/// two's mean.
fn quantile(values: &[f64], q: f64) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if q == 0.5 && n > 0 && n.is_multiple_of(2) {
        return (v[n / 2 - 1] + v[n / 2]) / 2.0;
    }
    v.get(((q * n as f64).ceil() as usize).clamp(1, n.max(1)) - 1)
        .copied()
        .unwrap_or(f64::NAN)
}

/// One criterion: where it applies, the value that must not pass the limit (None: not met at
/// all, e.g. never recovered), and how to print it.
struct Criterion {
    name: &'static str,
    scenarios: &'static [&'static str],
    limit: f64,
    value: fn(&Summary, u64) -> Option<f64>,
}

const EVERY: &[&str] = &["A", "E2", "C", "F", "H", "I1", "I2", "J", "E"];

/// Items 44's and 45's criteria, and the two the test keeps from item 40. Lower is better in
/// every one (a floor is written as its shortfall).
const CRITERIA: [Criterion; 11] = [
    Criterion {
        name: "44 queue over 80% from 20 s on, % of the time (2)",
        scenarios: &["A", "E2", "C", "F", "I1", "I2", "J", "E"],
        limit: 2.0,
        value: |s, _| {
            let rest = s.duration.saturating_sub(Duration::from_secs(20));
            Some(s.queue_over_80_after_20.as_secs_f64() * 100.0 / rest.as_secs_f64())
        },
    },
    // Instead of the one above (H's queue fills before any report can show the fall)
    Criterion {
        name: "H queue over 80% per fall of the link's rate, s (4)",
        scenarios: &["H"],
        limit: 4.0,
        value: |s, _| s.queue_over_80_per_fall.map(|d| d.as_secs_f64()),
    },
    Criterion {
        name: "44 dropped, % of the bytes (under 1)",
        scenarios: EVERY,
        limit: 1.0,
        value: |s, _| Some(s.dropped_share * 100.0),
    },
    Criterion {
        name: "44 stalls over 7490a6f's, s (1)",
        scenarios: EVERY,
        limit: 1.0,
        value: |s, seed| {
            // Seeds past the recorded ones are not judged
            let frozen = rate_sim::recorded_7490a6f_stall(s.scenario, seed);
            let frozen = frozen.map_or(f64::INFINITY, |d| d.as_secs_f64());
            Some(s.stall_time.as_secs_f64() - frozen)
        },
    },
    Criterion {
        name: "44 failed probes within 15 s (1)",
        scenarios: EVERY,
        limit: 1.0,
        value: |s, _| Some(s.probe_failures_in_15_s as f64),
    },
    Criterion {
        name: "44 H back at 3.5 Mbit/s, s after the link (60)",
        scenarios: &["H"],
        limit: 60.0,
        value: |s, _| s.recovery.map(|d| d.as_secs_f64()),
    },
    Criterion {
        name: "44 J at the floor after a decrease, s (20)",
        scenarios: &["J"],
        limit: 20.0,
        value: |s, _| Some(s.floor_after_decrease.as_secs_f64()),
    },
    Criterion {
        name: "45 I1 decreases (0)",
        scenarios: &["I1"],
        limit: 0.0,
        value: |s, _| Some(s.decreases as f64),
    },
    Criterion {
        name: "45 I1 goodput from 20 s on under 3500 kbit/s by (0)",
        scenarios: &["I1"],
        limit: 0.0,
        value: |s, _| Some((3_500.0 - s.goodput_after_20 / 1000.0).max(0.0)),
    },
    Criterion {
        name: "45 A, E2 first drop to decrease, s (3)",
        scenarios: &["A", "E2"],
        limit: 3.0,
        value: |s, _| Some(s.overflow_reaction.map_or(0.0, |d| d.as_secs_f64())),
    },
    Criterion {
        name: "40 C at the ceiling, s (14)",
        scenarios: &["C"],
        limit: 14.0,
        value: |s, _| s.ceiling_at.map(|d| d.as_secs_f64()),
    },
];

/// Every criterion over the seeds, as at items 50 and 52 and now: the worst,
/// and each scenario and seed over the limit.
fn criteria(model: &Model, seeds: u64) {
    let tables = [
        ("as at item 50", Ctl::Without),
        ("as at item 52", Ctl::Prev),
        ("now", Ctl::Now),
    ];
    let rows: Vec<(Summary, u64, &str)> = std::thread::scope(|scope| {
        let handles: Vec<_> = EVERY
            .iter()
            .flat_map(|name| tables.iter().map(move |table| (name, table)))
            .map(|(name, (what, ctl))| {
                scope.spawn(move || {
                    let scenario = scenario(name);
                    (1..=seeds)
                        .map(|seed| {
                            let o = simulate(&scenario, model, seed, *ctl);
                            (summary(&scenario, &o, model), seed, *what)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("a run"))
            .collect()
    });
    println!(
        "criteria of items 44 and 45 (the limit in brackets), {seeds} seeds each of {}",
        EVERY.join(" ")
    );
    for (what, _) in &tables {
        println!("\n{what}:");
        for c in &CRITERIA {
            let values: Vec<(&str, u64, Option<f64>)> = rows
                .iter()
                .filter(|(s, _, l)| l == what && c.scenarios.contains(&s.scenario))
                .map(|(s, seed, _)| (s.scenario, *seed, (c.value)(s, *seed)))
                .collect();
            let failed = |v: &Option<f64>| v.is_none_or(|v| v > c.limit);
            let fails = values.iter().filter(|(_, _, v)| failed(v)).count();
            println!(
                "  {:<55} {}",
                c.name,
                if fails == 0 {
                    "PASS".to_owned()
                } else {
                    format!("FAIL in {fails} of {}", values.len())
                }
            );
            for name in c.scenarios {
                let of: Vec<_> = values.iter().filter(|(n, _, _)| n == name).collect();
                let bad: Vec<String> = of
                    .iter()
                    .filter(|(_, _, v)| failed(v))
                    .map(|(_, seed, v)| match v {
                        Some(v) => format!("{seed}: {v:.2}"),
                        None => format!("{seed}: never"),
                    })
                    .collect();
                if !bad.is_empty() {
                    println!(
                        "      {name:<2} {} of {}: {}",
                        bad.len(),
                        of.len(),
                        bad.join(", ")
                    );
                }
            }
        }
    }
}

/// A rate that does not depend on what comes back: 4 Mbit/s up to `until`, then `after`.
struct Set {
    until: Duration,
    after: u32,
    now: u32,
}

impl Set {
    fn new(until: f64, after: u32) -> Self {
        let until = Duration::from_secs_f64(until);
        Self {
            until,
            after,
            now: if until.is_zero() { after } else { 4_000_000 },
        }
    }
}

impl Control for Set {
    fn start_bps(&self) -> u32 {
        self.now
    }
    fn observe(&mut self, _viewer: u32, _sample: streamer_client::rate_adapt::Sample) {}
    fn encoder_skipped(&mut self) {}
    fn tick(&mut self, _now: Duration) -> TickOutcome {
        TickOutcome {
            applied_bps: self.now,
            change: None,
            decreased: false,
            signal: None,
            probe: None,
            note: String::new(),
        }
    }
    fn due_at(&self) -> Option<Duration> {
        (self.now != self.after).then_some(self.until)
    }
    fn retry(&mut self, now: Duration) -> Option<u32> {
        (now >= self.until && self.now != self.after).then(|| {
            self.now = self.after;
            self.after
        })
    }
    /// No boost, as after a congestion
    fn keyframe_boost(&self) -> bool {
        false
    }
}

/// Where item 52's failures come from: what no controller could pass, and what this one did
/// between the overflow and its decrease.
fn failures(model: &Model, seeds: u64) {
    let mean_of = |name: &str, make: &dyn Fn() -> Set| {
        let scenario = scenario(name);
        let (mut over, mut drop) = (0.0, 0.0);
        for seed in 1..=seeds {
            let o = rate_sim::run(&scenario, &mut make(), model, DEFAULT_PACER_FACTOR, seed);
            let s = summary(&scenario, &o, model);
            let rest = s.duration.saturating_sub(Duration::from_secs(20));
            over += s.queue_over_80_after_20.as_secs_f64() * 100.0 / rest.as_secs_f64();
            drop += s.dropped_share * 100.0;
        }
        (over / seeds as f64, drop / seeds as f64)
    };
    println!(
        "\nH, a rate that knows the link: 4 Mbit/s until it drops at 30 s and this long after, \
         then 1.63 (the capacity cap's)\n  s after | q>80% % of the time, drop %"
    );
    for late in [0.5, 1.0, 1.3, 1.5, 2.0, 2.6] {
        let (over, drop) = mean_of("H", &|| Set::new(30.0 + late, 1_630_000));
        println!("  {late:>7.1} | {over:>5.2} {drop:>5.2}");
    }
    println!("\nE, a fixed rate: kbit/s | q>80% % of the time, drop %");
    for bps in [1_500_000, 1_200_000, 1_100_000, 1_000_000, 900_000] {
        let (over, drop) = mean_of("E", &|| Set::new(0.0, bps));
        println!("  {:>7} | {over:>6.2} {drop:>5.2}", bps / 1000);
    }
    println!(
        "\nthe overflow: first drop to the first decrease, mean s (max); ticks \
             in between that raised the rate, that had no RTT; never received, % of the packets, \
             mean (max); over all ticks: no report, a report without an RTT, %"
    );
    for name in ["A", "E2", "H"] {
        let scenario = scenario(name);
        let (mut gaps, mut raised, mut blind, mut lost) = (Vec::new(), 0, 0, Vec::new());
        let (mut ticks, mut no_report, mut no_rtt) = (0usize, 0usize, 0usize);
        for seed in 1..=seeds {
            let o = simulate(&scenario, model, seed, Ctl::Now);
            lost.push(o.packets_never_received as f64 * 100.0 / o.packets_sent as f64);
            ticks += o.seconds.len();
            no_report += o.seconds.iter().filter(|s| !s.new_report).count();
            let blind_report = |s: &&rate_sim::Second| s.new_report && s.rtt.is_none();
            no_rtt += o.seconds.iter().filter(blind_report).count();
            // H's overflow is the one after its link drops
            let from = rate_sim::link_drop(&scenario).unwrap_or_default();
            let Some(&first) = o.drops.iter().find(|&&at| at >= from) else {
                continue;
            };
            let after = o.seconds.iter().filter(|s| s.at >= first);
            let before: Vec<_> = after.take_while(|s| !s.decreased).collect();
            raised += before.iter().filter(|s| s.note == "increase").count();
            blind += before.iter().filter(|s| s.rtt.is_none()).count();
            if let Some(d) = o.seconds.iter().find(|s| s.at >= first && s.decreased) {
                gaps.push((d.at - first).as_secs_f64());
            }
        }
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
        let share = |n: usize| n as f64 * 100.0 / ticks as f64;
        println!(
            "  {name:<2} {:.2} ({:.2}) in {} runs; {raised}, {blind}; {:.2} ({:.2}); {:.0}, \
                 {:.0}",
            mean(&gaps),
            quantile(&gaps, 1.0),
            gaps.len(),
            mean(&lost),
            quantile(&lost, 1.0),
            share(no_report),
            share(no_rtt),
        );
    }
    println!(
        "  recorded 2026-12-17: never received A 0.05, 0.03; E2 0.38, 0.59, 0, 0.61; H 0.32; \
         no report 7-18% of the ticks, a report without an RTT 4-14%"
    );
    println!(
        "\nJ, the start: seed: first picture s, stall s (7490a6f's); refused over budget by then"
    );
    let mut line = Vec::new();
    for seed in 1..=seeds {
        let whole = scenario("J");
        let s = summary(&whole, &simulate(&whole, model, seed, Ctl::Now), model);
        let Some(first) = s.first_picture else {
            continue;
        };
        if first < Duration::from_millis(600) && s.stall_time.is_zero() {
            continue;
        }
        let start = Scenario {
            duration: first,
            ..whole
        };
        let o = simulate(&start, model, seed, Ctl::Now);
        line.push(format!(
            "{seed}: {:.2}, {:.1} ({:.1}); {} of {} asked",
            first.as_secs_f64(),
            s.stall_time.as_secs_f64(),
            rate_sim::recorded_7490a6f_stall("J", seed).map_or(f64::NAN, |d| d.as_secs_f64()),
            o.denied[3],
            o.asked
        ));
    }
    println!("  {}", line.join("\n  "));
}

/// Item 51: the IDR before the browser's PLI, without it (`w/o`) and with it (`now`). Its
/// criteria (20 seeds): E2's stall in the first 12 s at most 2.0 s (median) and 3.0 s (p90); no
/// trigger on C, G, I1, J and F; A's and H's drop no more than 0.06 points worse (mean). Every
/// trigger, with what was wrong with it if anything; A with and without.
fn item_51(model: &Model, seeds: u64) {
    let names = ["E2", "A", "H", "C", "G", "I1", "J", "F", "I2", "E"];
    println!(
        "item 51, {seeds} seeds: without (w/o) and with (now) the IDR before the PLI\n\
         scen ctl  | stall<12 s med  p90  max | H 30-42 s med p90 max | stall run s | PLIs | \
         IDRs | triggers (seeds) | drop% mean  max | fps  | goodput>20"
    );
    let mut errors = Vec::new();
    let mut triggers = Vec::new();
    for name in names {
        let scenario = scenario(name);
        for ctl in [Ctl::Without, Ctl::Now] {
            let runs: Vec<(u64, Outcome, Summary)> = each_seed(seeds, |seed| {
                let o = simulate(&scenario, model, seed, ctl);
                let s = summary(&scenario, &o, model);
                (seed, o, s)
            });
            let stalls = |from: u64| -> Vec<f64> {
                let (from, to) = (Duration::from_secs(from), Duration::from_secs(from + 12));
                runs.iter()
                    .map(|(_, _, s)| {
                        s.stall_list
                            .iter()
                            .filter(|&&(at, _)| at >= from && at < to)
                            .map(|(_, l)| l.as_secs_f64())
                            .fold(0.0, |a, b| a + b)
                    })
                    .collect()
            };
            let spread = |v: &[f64]| {
                let q = |p| quantile(v, p);
                format!("{:>4.1} {:>4.1} {:>4.1}", q(0.5), q(0.9), q(1.0))
            };
            let mean = |f: &dyn Fn(&Outcome, &Summary) -> f64| {
                runs.iter().map(|(_, o, s)| f(o, s)).sum::<f64>() / runs.len() as f64
            };
            let drops: Vec<f64> = runs.iter().map(|r| r.2.dropped_share * 100.0).collect();
            println!(
                "{name:<4} {:<4} |          {} | {:>21} | {:>11.2} | {:>4.2} | {:>4.1} | \
                 {:>8} ({:>2})    | {:>5.2} {:>5.2}     | {:>4.1} | {:>6.0}",
                ctl.label(),
                spread(&stalls(0)),
                if name == "H" {
                    spread(&stalls(30))
                } else {
                    "-".to_owned()
                },
                mean(&|_, s| s.stall_time.as_secs_f64()),
                mean(&|o, _| f64::from(o.plis)),
                mean(&|o, _| f64::from(o.idrs)),
                runs.iter().map(|r| r.1.proactive_idrs.len()).sum::<usize>(),
                runs.iter()
                    .filter(|r| !r.1.proactive_idrs.is_empty())
                    .count(),
                mean(&|_, s| s.dropped_share * 100.0),
                quantile(&drops, 1.0),
                mean(&|_, s| s.fps),
                mean(&|_, s| s.goodput_after_20 / 1000.0),
            );
            for (seed, o, _) in &runs {
                for asked in &o.proactive_idrs {
                    let at = asked.at.as_secs_f64();
                    let pli = pli_on_top(o, asked, model);
                    let mut wrong = Vec::new();
                    if asked.missing == 0 {
                        wrong.push("nothing missing at the browser".to_owned());
                    }
                    if let Some(p) = pli {
                        wrong.push(format!("a PLI too, at {:.2} s", p.as_secs_f64()));
                    }
                    let shown = asked.shown.map_or("not shown".to_owned(), |t| {
                        format!("shown at {:.2} s", t.as_secs_f64())
                    });
                    let line = format!(
                        "{name} seed {seed} at {at:.2} s: rule {}, loss {:.1}%, too old {}, wait \
                         {} ms; {} packets missing, frozen {:.2} s; {shown}{}",
                        asked.trigger.rule,
                        asked.trigger.loss * 100.0,
                        asked.trigger.too_old,
                        asked.trigger.wait.as_millis(),
                        asked.missing,
                        asked.frozen.as_secs_f64(),
                        if wrong.is_empty() {
                            String::new()
                        } else {
                            format!("  <- {}", wrong.join("; "))
                        }
                    );
                    if !wrong.is_empty() {
                        errors.push(line.clone());
                    }
                    triggers.push((asked.shown.is_some(), line));
                }
            }
        }
    }
    let lost = triggers.iter().filter(|(shown, _)| !shown).count();
    println!(
        "\ntriggers: {}; their IDR not shown (lost packets on the way): {lost}; wrong (nothing \
         missing, or a PLI on top): {}",
        triggers.len(),
        errors.len()
    );
    for line in &errors {
        println!("  {line}");
    }
    cooldowns(model, seeds);
    if std::env::args().any(|a| a == "--per-seed") {
        println!("\nevery trigger:");
        for (_, line) in &triggers {
            println!("  {line}");
        }
    }
}

/// The PLI the browser sent before `asked`'s IDR showed, still on its way or later when the
/// streamer asked: it brings a second IDR.
fn pli_on_top(o: &Outcome, asked: &rate_sim::ProactiveAsked, model: &Model) -> Option<Duration> {
    let in_flight = asked.at.saturating_sub(model.one_way);
    let shown = asked.shown?;
    let mut plis = o.pli_log.iter().copied();
    plis.find(|&p| p >= in_flight && p < shown)
}

/// Item 51's rule with other cooldowns than its 5 s, on the links where it triggers: the stall
/// of the first overflow (H's from 30 s), triggers, PLIs and drop.
fn cooldowns(model: &Model, seeds: u64) {
    println!(
        "\nthe cooldown (5 s in the streamer)\n\
         scen cooldown | overflow stall s med  p90  max | stall run s | triggers | PLIs | drop% \
         mean  max"
    );
    for name in ["E2", "A", "H", "E"] {
        let scenario = scenario(name);
        let from = Duration::from_secs(if name == "H" { 30 } else { 0 });
        for cooldown in [None, Some(0), Some(1), Some(2), Some(3), Some(5)] {
            let tuning = Tuning {
                proactive_idr: cooldown.map(|s| Rule {
                    cooldown: Duration::from_secs(s),
                    ..Rule::default()
                }),
                ..Tuning::default()
            };
            let (mut stalls, mut drops) = (Vec::new(), Vec::new());
            let (mut run, mut triggers, mut plis) = (0.0, 0, 0);
            let runs = each_seed(seeds, |seed| {
                let mut control = Current::new(model.ceiling_bps, tuning);
                let o = rate_sim::run(&scenario, &mut control, model, DEFAULT_PACER_FACTOR, seed);
                let s = summary(&scenario, &o, model);
                (o, s)
            });
            for (o, s) in &runs {
                stalls.push(
                    s.stall_list
                        .iter()
                        .filter(|&&(at, _)| at >= from && at < from + Duration::from_secs(12))
                        .map(|(_, l)| l.as_secs_f64())
                        .fold(0.0, |a, b| a + b),
                );
                drops.push(s.dropped_share * 100.0);
                run += s.stall_time.as_secs_f64();
                triggers += o.proactive_idrs.len();
                plis += o.plis;
            }
            let n = seeds as f64;
            println!(
                "{name:<4} {:<8} |              {:>4.1} {:>4.1} {:>4.1} | {:>11.2} | {:>8} | \
                 {:>4.2} | {:>10.3} {:>5.2}",
                cooldown.map_or("no rule".to_owned(), |s| format!("{s} s")),
                quantile(&stalls, 0.5),
                quantile(&stalls, 0.9),
                quantile(&stalls, 1.0),
                run / n,
                triggers,
                f64::from(plis) / n,
                drops.iter().sum::<f64>() / n,
                quantile(&drops, 1.0),
            );
        }
    }
}

/// The IDR before the browser's PLI with other losses than the streamer's (the refusals as they
/// are): per scenario the stall of the first overflow (H's from 30 s), the triggers, those for
/// nothing (no packet missing at the browser), those with a PLI on top (sent before their IDR
/// showed: two IDRs), PLIs and drop. Then the criteria each loss meets: no trigger on C, G, I1,
/// J, F and I2; H's PLIs on top no more than at 10%; E2's stall at most 2.0 s (median) and 3.0 s
/// (p90); E's drop at most 38%. Branch (a) alone: the loss with any refusal, without (c).
fn loss_thresholds(model: &Model, seeds: u64) {
    println!(
        "the loss that triggers the IDR before the PLI, {seeds} seeds\n\
         scen loss    | overflow stall s med  p90  max | stall run s | triggers (seeds) | nothing \
         missing | PLI on top | PLIs | drop% mean  max"
    );
    let losses = [None, Some(0.10), Some(0.07), Some(0.05)];
    let label =
        |loss: Option<f64>| loss.map_or("no rule".to_owned(), |l| format!("{:.0}%", l * 100.0));
    // Per loss: triggers where there should be none, H's PLIs on top, E2's stalls, E's drop
    let mut verdicts = vec![(0, 0, 0.0, 0.0, 0.0); losses.len()];
    for name in ["E2", "A", "H", "E", "C", "G", "I1", "J", "F", "I2"] {
        let scenario = scenario(name);
        let from = Duration::from_secs(if name == "H" { 30 } else { 0 });
        for (loss, verdict) in losses.into_iter().zip(&mut verdicts) {
            let tuning = Tuning {
                proactive_idr: loss.map(|loss| Rule {
                    loss,
                    low_loss: None,
                    ..Rule::default()
                }),
                ..Tuning::default()
            };
            let runs = each_seed(seeds, |seed| {
                let mut control = Current::new(model.ceiling_bps, tuning);
                let o = rate_sim::run(&scenario, &mut control, model, DEFAULT_PACER_FACTOR, seed);
                let s = summary(&scenario, &o, model);
                (o, s)
            });
            let first = |s: &Summary| {
                let within = |at: Duration| at >= from && at < from + Duration::from_secs(12);
                let of = s.stall_list.iter().filter(|&&(at, _)| within(at));
                of.map(|(_, l)| l.as_secs_f64()).fold(0.0, |a, b| a + b)
            };
            let stalls: Vec<f64> = runs.iter().map(|(_, s)| first(s)).collect();
            let drops: Vec<f64> = runs.iter().map(|(_, s)| s.dropped_share * 100.0).collect();
            let n = seeds as f64;
            let asked = || {
                runs.iter()
                    .flat_map(|(o, _)| o.proactive_idrs.iter().map(move |a| (o, a)))
            };
            let triggers = asked().count();
            let nothing = asked().filter(|(_, a)| a.missing == 0).count();
            let on_top = asked()
                .filter(|(o, a)| pli_on_top(o, a, model).is_some())
                .count();
            let drop = drops.iter().sum::<f64>() / n;
            println!(
                "{name:<4} {:<7} |              {:>4.1} {:>4.1} {:>4.1} | {:>11.2} | {:>8} \
                 ({:>3})   | {:>15} | {:>10} | {:>4.2} | {:>10.3} {:>5.2}",
                label(loss),
                quantile(&stalls, 0.5),
                quantile(&stalls, 0.9),
                quantile(&stalls, 1.0),
                runs.iter()
                    .map(|(_, s)| s.stall_time.as_secs_f64())
                    .sum::<f64>()
                    / n,
                triggers,
                runs.iter()
                    .filter(|(o, _)| !o.proactive_idrs.is_empty())
                    .count(),
                nothing,
                on_top,
                runs.iter().map(|(o, _)| f64::from(o.plis)).sum::<f64>() / n,
                drop,
                quantile(&drops, 1.0),
            );
            match name {
                "E2" => (verdict.2, verdict.3) = (quantile(&stalls, 0.5), quantile(&stalls, 0.9)),
                "H" => verdict.1 = on_top,
                "E" => verdict.4 = drop,
                "A" => {}
                _ => verdict.0 += triggers,
            }
        }
    }
    println!(
        "\nloss | triggers on C G I1 J F I2 (0) | H's PLIs on top (as at 10%) | E2 median (2.0), \
         p90 (3.0) | E drop% (38)"
    );
    let today = verdicts[1].1;
    for (loss, &(spurious, on_top, median, p90, drop)) in losses.into_iter().zip(&verdicts).skip(1)
    {
        let pass = spurious == 0 && on_top <= today && median <= 2.0 && p90 <= 3.0 && drop <= 38.0;
        println!(
            "{:<4} | {spurious:>28} | {on_top:>27} | {median:>15.1} {p90:>10.1} | {drop:>11.2} | {}",
            label(loss),
            if pass { "PASS" } else { "FAIL" }
        );
    }
}

/// The rule as it is, (a) or (c), against (a) alone and no rule, over `seeds` seeds: per scenario
/// the stall of the first overflow (H's from 30 s: median, p90, worst), the triggers (by branch;
/// seeds), those with the picture already whole (nothing missing at the browser), those with a
/// PLI on top, those whose IDR never showed, PLIs and drop. Then the criteria: no trigger on C, G,
/// I1, J, F and I2; E2's median no worse than (a)'s and its p90 at most 3.0 s; H's PLIs on top no
/// more than (a)'s; E's drop at most 38%.
fn union(model: &Model, seeds: u64) {
    let rules = [
        ("no rule", None),
        (
            "(a)",
            Some(Rule {
                low_loss: None,
                ..Rule::default()
            }),
        ),
        ("(a)|(c)", Some(Rule::default())),
    ];
    println!(
        "the IDR before the PLI, (a) or (c), {seeds} seeds\n\
         scen rule    | overflow stall s med  p90  max | triggers  a    c (seeds) | whole | \
         PLI on top | not shown | PLIs | drop% mean  max"
    );
    // Per rule: triggers where there should be none, H's PLIs on top, E2's median and p90, E's
    // drop, and per E2, A and H the triggers and those with the picture whole
    #[derive(Default, Clone)]
    struct Verdict {
        spurious: usize,
        on_top: usize,
        median: f64,
        p90: f64,
        drop: f64,
        whole: Vec<(&'static str, usize, usize)>,
    }
    let mut verdicts = vec![Verdict::default(); rules.len()];
    for name in ["E2", "A", "H", "E", "C", "G", "I1", "J", "F", "I2"] {
        let scenario = scenario(name);
        let from = Duration::from_secs(if name == "H" { 30 } else { 0 });
        for ((label, rule), verdict) in rules.iter().zip(&mut verdicts) {
            let tuning = Tuning {
                proactive_idr: *rule,
                ..Tuning::default()
            };
            let runs = each_seed(seeds, |seed| {
                let mut control = Current::new(model.ceiling_bps, tuning);
                let o = rate_sim::run(&scenario, &mut control, model, DEFAULT_PACER_FACTOR, seed);
                let s = summary(&scenario, &o, model);
                (o, s)
            });
            let first = |s: &Summary| {
                let within = |at: Duration| at >= from && at < from + Duration::from_secs(12);
                let of = s.stall_list.iter().filter(|&&(at, _)| within(at));
                of.map(|(_, l)| l.as_secs_f64()).fold(0.0, |a, b| a + b)
            };
            let stalls: Vec<f64> = runs.iter().map(|(_, s)| first(s)).collect();
            let drops: Vec<f64> = runs.iter().map(|(_, s)| s.dropped_share * 100.0).collect();
            let asked = || {
                runs.iter()
                    .flat_map(|(o, _)| o.proactive_idrs.iter().map(move |a| (o, a)))
            };
            let triggers = asked().count();
            let of_c = asked().filter(|(_, a)| a.trigger.rule == Branch::C).count();
            let whole = asked().filter(|(_, a)| a.missing == 0).count();
            let on_top = asked()
                .filter(|(o, a)| pli_on_top(o, a, model).is_some())
                .count();
            // An IDR asked for in the last 3 s may still be on its way when the run ends
            let not_shown = asked()
                .filter(|(o, a)| a.shown.is_none() && a.at + Duration::from_secs(3) < o.duration)
                .count();
            let n = seeds as f64;
            let drop = drops.iter().sum::<f64>() / n;
            println!(
                "{name:<4} {label:<7} |              {:>4.1} {:>4.1} {:>4.1} | {:>8} {:>4} {:>4} \
                 ({:>3}) | {:>5} | {:>10} | {:>9} | {:>4.2} | {:>10.3} {:>5.2}",
                quantile(&stalls, 0.5),
                quantile(&stalls, 0.9),
                quantile(&stalls, 1.0),
                triggers,
                triggers - of_c,
                of_c,
                runs.iter()
                    .filter(|(o, _)| !o.proactive_idrs.is_empty())
                    .count(),
                whole,
                on_top,
                not_shown,
                runs.iter().map(|(o, _)| f64::from(o.plis)).sum::<f64>() / n,
                drop,
                quantile(&drops, 1.0),
            );
            match name {
                "E2" => {
                    (verdict.median, verdict.p90) = (quantile(&stalls, 0.5), quantile(&stalls, 0.9))
                }
                "H" => verdict.on_top = on_top,
                "E" => verdict.drop = drop,
                "A" => {}
                _ => verdict.spurious += triggers,
            }
            if matches!(name, "E2" | "A" | "H") {
                verdict.whole.push((name, whole, triggers));
            }
        }
    }
    println!(
        "\nrule    | triggers on C G I1 J F I2 (0) | H's PLIs on top (as (a)) | E2 median (as (a)), \
         p90 (3.0) | E drop% (38) | whole at the trigger: E2, A, H"
    );
    let a = verdicts[1].clone();
    for ((label, _), v) in rules.iter().zip(&verdicts).skip(1) {
        let pass = v.spurious == 0
            && v.on_top <= a.on_top
            && v.median <= a.median
            && v.p90 <= 3.0
            && v.drop <= 38.0;
        let whole: Vec<String> = v
            .whole
            .iter()
            .map(|(name, whole, of)| format!("{name} {whole}/{of}"))
            .collect();
        println!(
            "{label:<7} | {:>29} | {:>24} | {:>19.1} {:>4.1} | {:>12.2} | {} | {}",
            v.spurious,
            v.on_top,
            v.median,
            v.p90,
            v.drop,
            whole.join(", "),
            if pass { "PASS" } else { "FAIL" }
        );
    }
}

/// Item 48, evaluated only: holding a NACK's answer. Per scenario, over the seeds: resent and
/// resent for nothing (the original arrived), kbit/s; NACKs held for a repeat; the repairs (a
/// lost original, a resend that arrived: from the original leaving to the resend arriving),
/// median and 90th percentile; stalls (worst), PLIs, decreases (mean) and goodput from 20 s.
fn resend_holds(model: &Model, seeds: u64) {
    let ms = Duration::from_millis;
    let holds = [
        ("at once", ResendHold::None),
        ("repeat", ResendHold::Repeat),
        ("age 20", ResendHold::Age(ms(20))),
        ("age 35", ResendHold::Age(ms(35))),
        ("age 50", ResendHold::Age(ms(50))),
        ("delay 20", ResendHold::Delay(ms(20))),
        ("delay 35", ResendHold::Delay(ms(35))),
        ("delay 50", ResendHold::Delay(ms(50))),
    ];
    println!(
        "item 48: holding a NACK's answer, {seeds} seeds\n\
         scen hold     | resent kbit/s (useless) | held  | repairs  median   p90 ms | stall s \
         max | PLIs | decr | goodput>20"
    );
    for name in ["I1", "A", "G", "J", "E2", "H"] {
        let scenario = scenario(name);
        for (label, hold) in holds {
            let model = Model {
                resend_hold: hold,
                ..*model
            };
            let (mut resent, mut useless, mut held, mut repairs) = (0.0, 0.0, 0u64, Vec::new());
            let (mut stall, mut plis, mut decreases, mut goodput) = (0.0f64, 0.0, 0.0, 0.0);
            for seed in 1..=seeds {
                let mut control = Current::new(model.ceiling_bps, Tuning::default());
                let o = rate_sim::run(&scenario, &mut control, &model, DEFAULT_PACER_FACTOR, seed);
                let s = summary(&scenario, &o, &model);
                resent += s.resent_bps / 1000.0;
                useless += s.useless_resent_bps / 1000.0;
                held += o.held_for_a_repeat;
                repairs.extend(o.repairs.iter().map(|d| d.as_secs_f64() * 1000.0));
                stall = stall.max(s.stall_time.as_secs_f64());
                plis += s.plis_per_minute * s.duration.as_secs_f64() / 60.0;
                decreases += s.decreases as f64;
                goodput += s.goodput_after_20 / 1000.0;
            }
            repairs.sort_by(f64::total_cmp);
            let q = |p: f64| {
                repairs
                    .get(((repairs.len().max(1) - 1) as f64 * p) as usize)
                    .copied()
                    .unwrap_or(f64::NAN)
            };
            let n = seeds as f64;
            println!(
                "{name:<4} {label:<8} | {:>9.0} ({:>9.0}) | {:>5} | {:>7} {:>7.0} {:>5.0} | {:>11.1} | {:>4.1} | {:>4.1} | {:>6.0}",
                resent / n,
                useless / n,
                held / seeds,
                repairs.len() as u64 / seeds,
                q(0.5),
                q(0.9),
                stall,
                plis / n,
                decreases / n,
                goodput / n,
            );
        }
    }
}

fn simulate(scenario: &Scenario, model: &Model, seed: u64, ctl: Ctl) -> Outcome {
    let mut control = Current::new(model.ceiling_bps, ctl.tuning());
    rate_sim::run(scenario, &mut control, model, DEFAULT_PACER_FACTOR, seed)
}

fn summary(scenario: &Scenario, outcome: &Outcome, model: &Model) -> Summary {
    outcome.summary(model.ceiling_bps, rate_sim::link_drop(scenario))
}

fn kbit(bps: f64) -> String {
    format!("{:.0}", bps / 1000.0)
}

fn secs(d: Option<Duration>) -> String {
    d.map_or("-".to_owned(), |d| format!("{:.1}", d.as_secs_f64()))
}

fn print_table(rows: &[(Summary, u64, &str)]) {
    println!(
        "scen ctl     seed | decr rev decr>20 | target>20 kbit/s | settled ceiling | q>80%>20 \
         drop% drop%>20 | deliv>20 | stalls stall_s after_adapt | PLI/min  fps | RTT low/high \
         | H overflow"
    );
    for (s, seed, label) in rows {
        println!(
            "{:<4} {:<7} {:>4} | {:>4} {:>3} {:>7} | {:>7}-{:<7} | {:>7} {:>7} | {:>7.1}s {:>5.2} \
             {:>7.2} | {:>8} | {:>6} {:>7.1} {:>11.1} | {:>7.1} {:>4.1} | {:>4}/{:<4} | {}",
            s.scenario,
            label,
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
    println!("     t | target | RTT ms | sent  deliv kbit/s | queue max | enc skip dec | decision");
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
            s.note,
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
         received {}; {} IDRs ({} lost packets in the full buffer, {} shown), {} PLIs",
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
        o.idrs_hit,
        o.idrs_shown,
        o.plis
    );
}
