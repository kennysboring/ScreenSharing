//! Pacing of one session's RTP packets, and its send statistics.
//!
//! Without pacing, an IDR (75-150 KB, 60-130 packets) leaves in one burst at the speed of the
//! socket, and a slow link drops its tail. A token bucket per session lets normal frames
//! through at once and spreads only the ones larger than about one average frame:
//! - rate: [`RATE_FACTOR`] times the stream's peak rate, so the bucket never holds the stream
//!   back on average (an IDR of 140 KB takes ~110 ms at 2.5 x 4 Mbit/s);
//! - depth: [`DEPTH_FRAMES`] average frames (peak rate / fps), so P-frames leave unpaced.
//!
//! The bucket only computes send times, from the clock values it is given; the session
//! sleeps until them. So it is tested without a runtime or a network.
//!
//! Without the `vaapi` feature only the file source exists, which is not paced.
#![cfg_attr(not(feature = "vaapi"), allow(dead_code))]

use std::time::{Duration, Instant};

/// Bucket rate as a multiple of the stream's peak rate.
pub const RATE_FACTOR: f64 = 2.5;
/// Bucket depth in average frames (peak rate / fps).
pub const DEPTH_FRAMES: f64 = 1.5;
/// How often a session prints its send statistics.
pub const STATS_INTERVAL: Duration = Duration::from_secs(10);

/// Rate and depth of a session's bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pacing {
    pub bytes_per_second: f64,
    pub depth_bytes: f64,
}

impl Pacing {
    /// For a stream of at most `peak_bps` at `fps` frames per second.
    pub fn for_stream(peak_bps: u32, fps: u32) -> Self {
        let peak_bytes = f64::from(peak_bps) / 8.0;
        Self {
            bytes_per_second: peak_bytes * RATE_FACTOR,
            depth_bytes: peak_bytes / f64::from(fps.max(1)) * DEPTH_FRAMES,
        }
    }
}

/// A token bucket that starts full.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    pacing: Pacing,
    tokens: f64,
    /// When `tokens` was last brought up to date
    at: Option<Instant>,
}

impl TokenBucket {
    pub fn new(pacing: Pacing) -> Self {
        Self {
            pacing,
            tokens: pacing.depth_bytes,
            at: None,
        }
    }

    /// When to send packets of `sizes` bytes, in order, none before `now`. Assumes they are
    /// sent at those times (the session sends one frame after the other).
    pub fn schedule(
        &mut self,
        now: Instant,
        sizes: impl IntoIterator<Item = usize>,
    ) -> Vec<Instant> {
        let Pacing {
            bytes_per_second: rate,
            depth_bytes: depth,
        } = self.pacing;
        let mut t = self.at.map_or(now, |at| at.max(now));
        // Refill up to `t`
        if let Some(at) = self.at {
            self.tokens = (self.tokens + (t - at).as_secs_f64() * rate).min(depth);
        }
        let mut times = Vec::new();
        for size in sizes {
            // A packet larger than the bucket waits for a full bucket, not forever
            let need = (size as f64).min(depth);
            if self.tokens < need {
                let wait = Duration::from_secs_f64((need - self.tokens) / rate);
                t += wait;
                self.tokens = need;
            }
            self.tokens -= need;
            times.push(t);
        }
        self.at = Some(t);
        times
    }
}

/// What one session sent, per [`STATS_INTERVAL`].
#[derive(Debug)]
pub struct SendStats {
    window_start: Instant,
    frames: u64,
    packets: u64,
    /// RTP bytes: 12-byte header plus payload (no SRTP, UDP or IP)
    bytes: u64,
    /// From the frame's publication by the source to its last packet written
    delay_sum: Duration,
    delay_max: Duration,
}

impl SendStats {
    pub fn new(now: Instant) -> Self {
        Self {
            window_start: now,
            frames: 0,
            packets: 0,
            bytes: 0,
            delay_sum: Duration::ZERO,
            delay_max: Duration::ZERO,
        }
    }

    /// One NAL sent as `packets` packets of `bytes` RTP bytes, `delay` after it was published.
    /// Returns the statistics line when the interval is over, and starts a new one.
    pub fn record(
        &mut self,
        now: Instant,
        packets: usize,
        bytes: usize,
        delay: Duration,
    ) -> Option<String> {
        self.frames += 1;
        self.packets += packets as u64;
        self.bytes += bytes as u64;
        self.delay_sum += delay;
        self.delay_max = self.delay_max.max(delay);
        let window = now.saturating_duration_since(self.window_start);
        if window < STATS_INTERVAL {
            return None;
        }
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let line = format!(
            "video: sent {:.0} kbit/s, {} packets, {} NALs | queue delay avg {:.1} ms, max {:.1} \
             ms",
            self.bytes as f64 * 8.0 / 1000.0 / window.as_secs_f64(),
            self.packets,
            self.frames,
            ms(self.delay_sum) / self.frames as f64,
            ms(self.delay_max)
        );
        *self = Self::new(now);
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// 1000 bytes/s, 100-byte bucket: easy numbers
    fn bucket() -> TokenBucket {
        TokenBucket::new(Pacing {
            bytes_per_second: 1000.0,
            depth_bytes: 100.0,
        })
    }

    fn offsets(t0: Instant, times: &[Instant]) -> Vec<u128> {
        times.iter().map(|t| (*t - t0).as_millis()).collect()
    }

    #[test]
    fn test_pacing_for_4_mbit_at_30_fps() {
        let p = Pacing::for_stream(4_000_000, 30);
        assert_eq!(p.bytes_per_second, 1_250_000.0); // 10 Mbit/s
        assert!((p.depth_bytes - 25_000.0).abs() < 1e-6, "{}", p.depth_bytes);
    }

    #[test]
    fn test_what_fits_the_bucket_leaves_at_once() {
        let t0 = Instant::now();
        let mut b = bucket();
        assert_eq!(offsets(t0, &b.schedule(t0, [40, 60])), [0, 0]);
    }

    #[test]
    fn test_a_burst_is_spread_at_the_rate() {
        let t0 = Instant::now();
        let mut b = bucket();
        // 100 from the full bucket, then 50 bytes every 50 ms
        assert_eq!(
            offsets(t0, &b.schedule(t0, [50, 50, 50, 50, 50])),
            [0, 0, 50, 100, 150]
        );
        // The next frame 10 ms after the last packet: 10 bytes in the bucket
        let next = b.schedule(t0 + 160 * MS, [50]);
        assert_eq!(offsets(t0, &next), [200]);
    }

    #[test]
    fn test_the_bucket_refills_while_idle_up_to_its_depth() {
        let t0 = Instant::now();
        let mut b = bucket();
        b.schedule(t0, [100]);
        // 10 s later it is full again, not 10000 bytes deep
        let later = t0 + 10_000 * MS;
        assert_eq!(
            offsets(t0, &b.schedule(later, [100, 100])),
            [10_000, 10_100]
        );
    }

    #[test]
    fn test_a_packet_larger_than_the_bucket_waits_for_a_full_one() {
        let t0 = Instant::now();
        let mut b = bucket();
        assert_eq!(offsets(t0, &b.schedule(t0, [500, 500])), [0, 100]);
    }

    #[test]
    fn test_send_stats_line_every_interval() {
        let t0 = Instant::now();
        let mut s = SendStats::new(t0);
        assert_eq!(s.record(t0 + 5_000 * MS, 10, 10_000, 20 * MS), None);
        let line = s.record(t0 + 10_000 * MS, 30, 15_000, 40 * MS);
        assert_eq!(
            line.as_deref(),
            Some(
                "video: sent 20 kbit/s, 40 packets, 2 NALs | queue delay avg 30.0 ms, max 40.0 \
                 ms"
            )
        );
        // A new interval
        assert_eq!(s.record(t0 + 11_000 * MS, 1, 100, MS), None);
    }
}
