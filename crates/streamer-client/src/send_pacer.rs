//! Pacing of one session's RTP packets, and its send statistics.
//!
//! Without pacing, an IDR (75-150 KB, 60-130 packets) leaves in one burst at the speed of the
//! socket, and a slow link drops its tail. A token bucket per session lets normal frames
//! through at once and spreads only the ones larger than about one average frame:
//! - rate: a factor ([`DEFAULT_PACER_FACTOR`], `--pacer-factor`) times the current rate (the
//!   encoder's CBR rate or VBR peak, which the rate controller moves), so the bucket never holds
//!   the stream back on average (an IDR of 140 KB takes ~130 ms at 2 x 4 Mbit/s); when the rate
//!   changes, [`TokenBucket::set_pacing`] reshapes the bucket without dropping anything;
//! - depth: [`DEPTH_FRAMES`] average frames (peak rate / fps), so P-frames leave unpaced.
//!
//! A session that falls behind drops frames until the next keyframe (see `video`); the limit is
//! [`queue_limit`]: 300 ms plus the time the last IDR itself takes through the bucket, at most
//! 1 s, so the frames right after an IDR never count as late because of it (that would drop
//! them, ask for another IDR, and cycle).
//!
//! The bucket only computes send times, from the clock values it is given; the session
//! sleeps until them. So it is tested without a runtime or a network.
//!
//! Without the `vaapi` feature only the file source exists, which is not paced.
#![cfg_attr(not(feature = "vaapi"), allow(dead_code))]

use std::time::{Duration, Instant};

/// Bucket rate as a multiple of the current rate, unless `--pacer-factor` says otherwise.
pub const DEFAULT_PACER_FACTOR: f64 = 2.0;
/// What `--pacer-factor` accepts.
pub const PACER_FACTOR_RANGE: std::ops::RangeInclusive<f64> = 1.0..=4.0;
/// A NAL that waited this long (plus the last IDR's own time through the bucket) means the
/// session fell behind...
pub const BASE_QUEUE_LIMIT: Duration = Duration::from_millis(300);
/// ...but never more than this.
pub const MAX_QUEUE_LIMIT: Duration = Duration::from_secs(1);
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
    /// For a stream of at most `peak_bps` at `fps` frames per second, the bucket filling at
    /// `factor` times that rate.
    pub fn for_stream(peak_bps: u32, fps: u32, factor: f64) -> Self {
        let peak_bytes = f64::from(peak_bps) / 8.0;
        Self {
            bytes_per_second: peak_bytes * factor,
            depth_bytes: peak_bytes / f64::from(fps.max(1)) * DEPTH_FRAMES,
        }
    }
}

/// How long `bytes` (an IDR) take through a full bucket at `pacing`.
pub fn drain_time(pacing: Pacing, bytes: usize) -> Duration {
    let beyond = (bytes as f64 - pacing.depth_bytes).max(0.0);
    Duration::from_secs_f64(beyond / pacing.bytes_per_second.max(1.0))
}

/// How long a NAL may have waited before the session counts as fallen behind: 300 ms plus
/// the last keyframe's own time through the bucket (`last_keyframe_bytes`), at most 1 s;
/// 300 ms without pacing.
pub fn queue_limit(pacing: Option<Pacing>, last_keyframe_bytes: usize) -> Duration {
    let drain = pacing.map_or(Duration::ZERO, |p| drain_time(p, last_keyframe_bytes));
    (BASE_QUEUE_LIMIT + drain).min(MAX_QUEUE_LIMIT)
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

    /// A new rate and depth (the encoder's rate changed). Nothing is dropped: packets already
    /// scheduled keep their times, the tokens saved stay up to the new depth, and from the
    /// last scheduled packet on the bucket fills at the new rate.
    pub fn set_pacing(&mut self, pacing: Pacing) {
        self.pacing = pacing;
        self.tokens = self.tokens.min(pacing.depth_bytes);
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
        let p = Pacing::for_stream(4_000_000, 30, DEFAULT_PACER_FACTOR);
        assert_eq!(p.bytes_per_second, 1_000_000.0); // 8 Mbit/s
        assert!((p.depth_bytes - 25_000.0).abs() < 1e-6, "{}", p.depth_bytes);
        let fast = Pacing::for_stream(4_000_000, 30, 2.5);
        assert_eq!(fast.bytes_per_second, 1_250_000.0);
    }

    #[test]
    fn test_queue_limit_adds_the_last_idrs_time_through_the_bucket() {
        // 1.5 Mbit/s, factor 2: 375 000 B/s, depth 9 375 B; a 125 KB IDR takes 308 ms
        let p = Pacing::for_stream(1_500_000, 30, 2.0);
        let drain = drain_time(p, 125_000);
        assert!((drain.as_secs_f64() - 0.308_333).abs() < 0.001, "{drain:?}");
        let limit = queue_limit(Some(p), 125_000);
        assert!((limit.as_secs_f64() - 0.608_333).abs() < 0.001, "{limit:?}");
        // Capped at 1 s; 300 ms without pacing or with an IDR that fits the bucket
        assert_eq!(queue_limit(Some(p), 1_000_000), MAX_QUEUE_LIMIT);
        assert_eq!(queue_limit(None, 125_000), BASE_QUEUE_LIMIT);
        assert_eq!(queue_limit(Some(p), 5_000), BASE_QUEUE_LIMIT);
    }

    /// The longest a P-frame waits when a session sends a 1.5 Mbit/s stream with a 125 KB IDR
    /// every 2 s through a bucket at `factor`: each frame is taken from the channel when the
    /// previous one has left, so its wait is the time the bucket held the frames before it.
    /// Panics if a P-frame waits longer than the limit: it would be dropped, a keyframe asked
    /// for, and the next IDR would do the same (a PLI cycle).
    fn worst_p_wait_at_1_5_mbit(factor: f64) -> Duration {
        let pacing = Pacing::for_stream(1_500_000, 30, factor);
        let mut bucket = TokenBucket::new(pacing);
        let t0 = Instant::now();
        let frame = Duration::from_secs(1) / 30;
        let packets = |bytes: usize| std::iter::repeat_n(1_200, bytes.div_ceil(1_200));
        let (mut free_at, mut worst) = (t0, Duration::ZERO);
        let mut last_idr = 0;
        for k in 0..180u32 {
            let published = t0 + frame * k;
            let idr = k % 60 == 0;
            let bytes = if idr { 125_000 } else { 6_250 };
            let start = published.max(free_at);
            let waited = start - published;
            if idr {
                last_idr = bytes;
            } else {
                assert!(
                    waited <= queue_limit(Some(pacing), last_idr),
                    "factor {factor}: frame {k} waited {waited:?}"
                );
                worst = worst.max(waited);
            }
            let times = bucket.schedule(start, packets(bytes));
            free_at = *times.last().expect("packets");
        }
        worst
    }

    #[test]
    fn test_a_125_kb_idr_at_1_5_mbit_drops_nothing() {
        // The default factor: the frames after the IDR wait up to ~278 ms (the fixed 300 ms
        // of before held too, by 22 ms)
        let default = worst_p_wait_at_1_5_mbit(DEFAULT_PACER_FACTOR);
        assert!(default < BASE_QUEUE_LIMIT, "{default:?}");
        // A slower bucket (factor 1.5): ~378 ms, which the fixed 300 ms would have dropped;
        // the limit with the IDR's own time (711 ms) does not
        let slow = worst_p_wait_at_1_5_mbit(1.5);
        assert!(slow > BASE_QUEUE_LIMIT, "{slow:?}");
    }

    #[test]
    fn test_a_rate_change_reshapes_the_bucket_without_losing_packets() {
        let t0 = Instant::now();
        let mut b = bucket(); // 1000 B/s, 100 B
        let first = b.schedule(t0, [50, 50, 50, 50]);
        assert_eq!(offsets(t0, &first), [0, 0, 50, 100]);
        // Half the rate and a smaller bucket: the next packets follow the new rate
        b.set_pacing(Pacing {
            bytes_per_second: 500.0,
            depth_bytes: 40.0,
        });
        let second = b.schedule(t0, [50, 50, 50]);
        assert_eq!(second.len(), 3, "every packet gets a time");
        assert!(second[0] >= first[3], "after the ones already scheduled");
        // The bucket holds at most 40 B now: each 50 B packet waits for a full one (40 B),
        // 80 ms at 500 B/s
        assert_eq!(offsets(t0, &second), [180, 260, 340]);
        // A faster rate again: tokens kept, spacing shortens
        b.set_pacing(Pacing {
            bytes_per_second: 2000.0,
            depth_bytes: 100.0,
        });
        let third = b.schedule(t0, [50, 50]);
        // Empty at 340 ms: 25 ms per 50 B at 2000 B/s
        assert_eq!(offsets(t0, &third), [365, 390]);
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
