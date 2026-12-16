//! What the NACK responder (`nack_responder` in the binary) allows itself: how old a packet it
//! still resends, how soon it resends the same one again, and its budget. Here, in the library,
//! so the rate simulator (`rate_sim`) answers NACKs by the same rules.

use std::time::{Duration, Instant};

/// Packets older than this are not resent (and not held).
pub const MAX_AGE: Duration = Duration::from_secs(1);
/// The same packet is not resent again sooner than this, or the RTT if longer.
pub const MIN_RESEND_INTERVAL: Duration = Duration::from_millis(100);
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
