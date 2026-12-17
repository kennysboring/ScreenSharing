//! What the NACK responder (`nack_responder` in the binary) allows itself: how old a packet it
//! still resends, how soon it resends the same one again, and its budget. Here, in the library,
//! so the rate simulator (`rate_sim`) answers NACKs by the same rules.

use crate::rate_adapt::RTT_VALID_FOR;
use std::time::{Duration, Instant};

/// Packets older than this are not resent (and not held).
pub const MAX_AGE: Duration = Duration::from_secs(1);
/// The same packet is not resent again sooner than this, or the RTT if longer.
pub const MIN_RESEND_INTERVAL: Duration = Duration::from_millis(100);
/// How soon the same packet may be resent again: the newest RTT the receiver reports brought, if
/// it came within [`RTT_VALID_FOR`] (as the rate controller reads it), [`MIN_RESEND_INTERVAL`] at
/// least. `reports` are the latest ones, the newest first: how long ago each came, and its RTT. One
/// that echoes the same sender report as the one before has none, and says nothing of the delay:
/// until 2026-12-17 it alone was read, and cut the interval to 100 ms with the RTT at 500.
pub fn resend_interval(
    reports: impl IntoIterator<Item = (Duration, Option<Duration>)>,
) -> Duration {
    reports
        .into_iter()
        .take_while(|&(age, _)| age <= RTT_VALID_FOR)
        .find_map(|(_, rtt)| rtt)
        .unwrap_or_default()
        .max(MIN_RESEND_INTERVAL)
}

/// Resends may use this share of the target (the rate sent over the last second without one)...
pub const BUDGET_SHARE: f64 = 0.15;
/// ...with this much of it at once.
pub const BUDGET_DEPTH: Duration = Duration::from_millis(100);

/// The resend budget: a bucket of bytes refilled at [`BUDGET_SHARE`] of the reference rate,
/// [`BUDGET_DEPTH`] deep.
#[derive(Debug, Default)]
pub struct Budget {
    tokens: Option<f64>,
    at: Option<Instant>,
}

impl Budget {
    /// Takes `bytes` if the budget at `now` holds them, for a reference rate of `bps`.
    pub fn take(&mut self, bytes: usize, bps: f64, now: Instant) -> bool {
        let rate = bps / 8.0 * BUDGET_SHARE;
        let depth = rate * BUDGET_DEPTH.as_secs_f64();
        let elapsed = self
            .at
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        let tokens = self
            .tokens
            .map_or(depth, |t| t + rate * elapsed.as_secs_f64())
            .min(depth);
        self.at = Some(now);
        if tokens >= bytes as f64 {
            self.tokens = Some(tokens - bytes as f64);
            true
        } else {
            self.tokens = Some(tokens);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_interval_is_the_newest_valid_rtt_100_ms_at_least() {
        let ms = Duration::from_millis;
        let interval = |reports: &[(u64, Option<u64>)]| {
            let reports = reports.iter().map(|&(age, rtt)| (ms(age), rtt.map(ms)));
            resend_interval(reports).as_millis()
        };
        assert_eq!(interval(&[]), 100, "no report");
        assert_eq!(interval(&[(200, Some(500))]), 500);
        assert_eq!(interval(&[(200, Some(60))]), 100, "100 ms at least");
        // The newest one without an RTT: the one before's
        assert_eq!(interval(&[(200, None), (900, Some(500))]), 500);
        assert_eq!(interval(&[(200, Some(120)), (900, Some(500))]), 120);
        // For 3 s
        assert_eq!(interval(&[(1_500, None), (3_000, Some(500))]), 500);
        assert_eq!(interval(&[(1_500, None), (3_001, Some(500))]), 100);
    }
}
