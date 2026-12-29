//! Pacing of one session's RTP packets, and its send statistics.
//!
//! Without pacing, an IDR (75-150 KB, 60-130 packets) leaves in one burst at the speed of the
//! socket, and a slow link drops its tail. A token bucket per session lets normal frames
//! through at once and spreads only the ones larger than about one average frame:
//! - sustained rate: a factor ([`DEFAULT_PACER_FACTOR`], 1.3, `--pacer-factor`) times the
//!   current rate (the encoder's CBR rate or VBR peak, which the rate controller moves). The
//!   encoder does not always keep to its rate (at a 1.5 Mbit/s target it produced 3.0-3.7
//!   Mbit/s at its QP ceiling, 2026-12-15): the bucket is what keeps the link below its
//!   capacity, and the excess waits in the queue, where the encoder's backpressure turns it
//!   into fewer frames (`vaapi_encoder::pacer`). At 2 x (before) the floor of 1.5 Mbit/s
//!   became a steady 3 Mbit/s, the whole of a 3 Mbit/s link;
//! - keyframe boost: while a keyframe's own NALs (SPS, PPS, IDR slices) pass, the bucket fills
//!   at [`KEYFRAME_BOOST`] (3) times the rate instead, or at the sustained rate if that is
//!   higher, so an IDR does not hold the frames behind it for long. It lasts only as long as
//!   the keyframe: (bytes - depth) / (3 x rate), ~140 ms for an 87 KB IDR at 1.5 Mbit/s;
//! - depth (the burst): [`DEPTH_FRAMES`] average frames (rate / fps), so P-frames of the
//!   expected size leave unpaced. Over 10 s it adds 0.05 s of the rate: the sent rate stays
//!   within 1.35 x the rate, the keyframes' boost apart;
//! - when the rate changes, [`TokenBucket::set_pacing`] reshapes the bucket without dropping
//!   anything.
//!
//! A session that falls behind drops frames until the next keyframe (see `video`); the limit is
//! [`queue_limit`]: 300 ms plus the time the last IDR itself takes through the bucket (at the
//! boost), at most 1 s, so the frames right after an IDR never count as late because of it
//! (that would drop them, ask for another IDR, and cycle). Keyframe NALs are never dropped for
//! waiting.
//!
//! The bucket only computes send times, from the clock values it is given; the session
//! sleeps until them. So it is tested without a runtime or a network.
//!
//! Without the `vaapi` feature only the file source exists, which is not paced.
#![cfg_attr(not(feature = "vaapi"), allow(dead_code))]

use std::time::{Duration, Instant};

/// Sustained bucket rate as a multiple of the current rate, unless `--pacer-factor` says
/// otherwise.
pub const DEFAULT_PACER_FACTOR: f64 = 1.3;
/// While a keyframe's NALs pass, the bucket fills at this multiple of the current rate (or at
/// the sustained rate, if that is higher): the most the pacer sends at, and only then.
pub const KEYFRAME_BOOST: f64 = 3.0;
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

/// Rates and depth of a session's bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pacing {
    /// The sustained rate
    pub bytes_per_second: f64,
    /// The rate while a keyframe's NALs pass
    pub keyframe_bytes_per_second: f64,
    pub depth_bytes: f64,
}

impl Pacing {
    /// For a stream of at most `peak_bps` at `fps` frames per second, the bucket filling at
    /// `factor` times that rate, and at [`KEYFRAME_BOOST`] times it (at least as fast) for
    /// keyframes.
    pub fn for_stream(peak_bps: u32, fps: u32, factor: f64) -> Self {
        let peak_bytes = f64::from(peak_bps) / 8.0;
        let sustained = peak_bytes * factor;
        Self {
            bytes_per_second: sustained,
            keyframe_bytes_per_second: (peak_bytes * KEYFRAME_BOOST).max(sustained),
            depth_bytes: peak_bytes / f64::from(fps.max(1)) * DEPTH_FRAMES,
        }
    }

    /// The same pacing with keyframes at the sustained rate: no boost (the rate controller
    /// allows it only while the viewers' RTT is clean, see `rate_adapt`).
    pub fn without_keyframe_boost(self) -> Self {
        Self {
            keyframe_bytes_per_second: self.bytes_per_second,
            ..self
        }
    }

    /// The same rate everywhere, keyframes included (tests).
    #[cfg(test)]
    fn flat(bytes_per_second: f64, depth_bytes: f64) -> Self {
        Self {
            bytes_per_second,
            keyframe_bytes_per_second: bytes_per_second,
            depth_bytes,
        }
    }
}

/// How long `bytes` (an IDR) take through a full bucket at `pacing`'s keyframe rate.
pub fn drain_time(pacing: Pacing, bytes: usize) -> Duration {
    let beyond = (bytes as f64 - pacing.depth_bytes).max(0.0);
    Duration::from_secs_f64(beyond / pacing.keyframe_bytes_per_second.max(1.0))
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

    /// When to send packets of `sizes` bytes, in order, none before `now`; a `keyframe`'s
    /// (SPS, PPS, IDR slices) at the boosted rate. Assumes they are sent at those times (the
    /// session sends one frame after the other).
    pub fn schedule(
        &mut self,
        now: Instant,
        sizes: impl IntoIterator<Item = usize>,
        keyframe: bool,
    ) -> Vec<Instant> {
        let Pacing {
            bytes_per_second: sustained,
            keyframe_bytes_per_second: boosted,
            depth_bytes: depth,
        } = self.pacing;
        let mut t = self.at.map_or(now, |at| at.max(now));
        // Refill up to `t`, at the sustained rate: the boost is only for the keyframe's packets
        if let Some(at) = self.at {
            self.tokens = (self.tokens + (t - at).as_secs_f64() * sustained).min(depth);
        }
        let rate = if keyframe { boosted } else { sustained };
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
        TokenBucket::new(Pacing::flat(1000.0, 100.0))
    }

    fn offsets(t0: Instant, times: &[Instant]) -> Vec<u128> {
        times.iter().map(|t| (*t - t0).as_millis()).collect()
    }

    #[test]
    fn test_pacing_for_4_mbit_at_30_fps() {
        let p = Pacing::for_stream(4_000_000, 30, DEFAULT_PACER_FACTOR);
        assert!((p.bytes_per_second - 650_000.0).abs() < 1e-6); // 5.2 Mbit/s
        assert_eq!(p.keyframe_bytes_per_second, 1_500_000.0); // 12 Mbit/s
        assert!((p.depth_bytes - 25_000.0).abs() < 1e-6, "{}", p.depth_bytes);
        // --bitrate 6M: 7.8 Mbit/s, 18 for a keyframe, and a burst of 37.5 KB
        let six = Pacing::for_stream(6_000_000, 30, DEFAULT_PACER_FACTOR);
        assert_eq!(six.bytes_per_second, 975_000.0);
        assert_eq!(six.keyframe_bytes_per_second, 2_250_000.0);
        assert_eq!(six.depth_bytes, 37_500.0);
        // A sustained rate over the boost (a test factor): keyframes are not slowed down
        let fast = Pacing::for_stream(4_000_000, 30, 3.5);
        assert_eq!(fast.bytes_per_second, 1_750_000.0);
        assert_eq!(fast.keyframe_bytes_per_second, 1_750_000.0);
    }

    #[test]
    fn test_without_the_boost_keyframes_pass_at_the_sustained_rate() {
        let p = Pacing::for_stream(4_000_000, 30, DEFAULT_PACER_FACTOR).without_keyframe_boost();
        assert!((p.keyframe_bytes_per_second - 650_000.0).abs() < 1e-6);
        assert_eq!(p.keyframe_bytes_per_second, p.bytes_per_second);
        // A keyframe's packets then leave as any others
        let t0 = Instant::now();
        let mut b = TokenBucket::new(
            Pacing {
                bytes_per_second: 1000.0,
                keyframe_bytes_per_second: 4000.0,
                depth_bytes: 100.0,
            }
            .without_keyframe_boost(),
        );
        assert_eq!(
            offsets(t0, &b.schedule(t0, [100, 100, 100], true)),
            [0, 100, 200]
        );
    }

    #[test]
    fn test_a_keyframe_passes_at_the_boost_and_the_frames_after_it_at_the_sustained_rate() {
        let t0 = Instant::now();
        // 1000 B/s sustained, 4000 B/s for keyframes, 100 B deep
        let mut b = TokenBucket::new(Pacing {
            bytes_per_second: 1000.0,
            keyframe_bytes_per_second: 4000.0,
            depth_bytes: 100.0,
        });
        // A 400 B keyframe in 100 B packets: the first from the bucket, then 25 ms apart
        assert_eq!(
            offsets(t0, &b.schedule(t0, [100, 100, 100, 100], true)),
            [0, 25, 50, 75]
        );
        // The next frame right after: 100 ms per 100 B again
        assert_eq!(offsets(t0, &b.schedule(t0, [100, 100], false)), [175, 275]);
    }

    #[test]
    fn test_queue_limit_adds_the_last_idrs_time_through_the_bucket() {
        // 1.5 Mbit/s: keyframes at 3 x = 562 500 B/s, depth 9 375 B; a 125 KB IDR takes 206 ms
        // (308 ms at the old 2 x), an 87 KB one 138 ms
        let p = Pacing::for_stream(1_500_000, 30, DEFAULT_PACER_FACTOR);
        let drain = drain_time(p, 125_000);
        assert!((drain.as_secs_f64() - 0.205_556).abs() < 0.001, "{drain:?}");
        let drain = drain_time(p, 87_000);
        assert!((drain.as_secs_f64() - 0.138_000).abs() < 0.001, "{drain:?}");
        let limit = queue_limit(Some(p), 125_000);
        assert!((limit.as_secs_f64() - 0.505_556).abs() < 0.001, "{limit:?}");
        // 1 Mbit/s: 375 000 B/s, depth 6 250 B; 125 KB in 317 ms, 87 KB in 215 ms
        let p = Pacing::for_stream(1_000_000, 30, DEFAULT_PACER_FACTOR);
        let drain = drain_time(p, 125_000);
        assert!((drain.as_secs_f64() - 0.316_667).abs() < 0.001, "{drain:?}");
        let drain = drain_time(p, 87_000);
        assert!((drain.as_secs_f64() - 0.215_333).abs() < 0.001, "{drain:?}");
        // Capped at 1 s; 300 ms without pacing or with an IDR that fits the bucket
        assert_eq!(queue_limit(Some(p), 1_000_000), MAX_QUEUE_LIMIT);
        assert_eq!(queue_limit(None, 125_000), BASE_QUEUE_LIMIT);
        assert_eq!(queue_limit(Some(p), 5_000), BASE_QUEUE_LIMIT);
    }

    /// The longest a P-frame waits when a session sends a 1.5 Mbit/s stream with a 125 KB IDR
    /// every 2 s through a bucket at `pacing`: each frame is taken from the channel when the
    /// previous one has left, so its wait is the time the bucket held the frames before it.
    /// Also how many P-frames waited longer than the limit: each would be dropped, a keyframe
    /// asked for, and the next IDR would do the same (a PLI cycle).
    fn worst_p_wait_at_1_5_mbit(pacing: Pacing) -> (Duration, usize) {
        let mut bucket = TokenBucket::new(pacing);
        let t0 = Instant::now();
        let frame = Duration::from_secs(1) / 30;
        let packets = |bytes: usize| std::iter::repeat_n(1_200, bytes.div_ceil(1_200));
        let (mut free_at, mut worst) = (t0, Duration::ZERO);
        let (mut last_idr, mut late) = (0, 0);
        for k in 0..180u32 {
            let published = t0 + frame * k;
            let idr = k % 60 == 0;
            let bytes = if idr { 125_000 } else { 6_250 };
            let start = published.max(free_at);
            let waited = start - published;
            if idr {
                last_idr = bytes;
            } else {
                late += usize::from(waited > queue_limit(Some(pacing), last_idr));
                worst = worst.max(waited);
            }
            let times = bucket.schedule(start, packets(bytes), idr);
            free_at = *times.last().expect("packets");
        }
        (worst, late)
    }

    #[test]
    fn test_a_125_kb_idr_at_1_5_mbit_drops_nothing() {
        // The default: the IDR at the 3 x boost (206 ms), then the P-frames behind it at 1.3 x.
        // The first P waits ~174 ms, under the fixed 300 ms and the 506 ms limit
        let default = Pacing::for_stream(1_500_000, 30, DEFAULT_PACER_FACTOR);
        let (worst, late) = worst_p_wait_at_1_5_mbit(default);
        assert_eq!(late, 0);
        assert!(
            worst > Duration::from_millis(160) && worst < Duration::from_millis(190),
            "{worst:?}"
        );
        // The same 1.3 x without a boost: this stream needs 1.975 Mbit/s on average (a 125 KB
        // IDR and 59 P-frames of 6 250 B every 2 s), over the bucket's 1.95. The queue never
        // empties, the waits grow past the limit, and the session would drop frames
        let unboosted = Pacing {
            keyframe_bytes_per_second: default.bytes_per_second,
            ..default
        };
        let (slow, late) = worst_p_wait_at_1_5_mbit(unboosted);
        assert!(slow > MAX_QUEUE_LIMIT / 2, "{slow:?}");
        assert!(late > 0);
    }

    /// What [`overproducing_encoder`] saw.
    #[cfg(feature = "vaapi")]
    struct Overproduction {
        /// (send time, bytes, keyframe) of every packet
        packets: Vec<(Duration, usize, bool)>,
        /// Encode times
        encodes: Vec<Duration>,
        skipped: u64,
        /// P-frames that waited longer than the queue limit (the session would drop them)
        late: usize,
    }

    /// 40 s of an encoder that produces twice its 1.5 Mbit/s target (12 500 B P-frames at
    /// 30 fps, 87 KB IDRs every 120 encoded frames), as on 2026-12-15, through one session and
    /// the encoder's backpressure: the screen pacer reads the session's longest wait before
    /// each encode, 1 ms steps, a capture every 1/60 s.
    #[cfg(feature = "vaapi")]
    fn overproducing_encoder(pacing: Pacing) -> Overproduction {
        use std::collections::VecDeque;
        use vaapi_encoder::{
            pacer::{FramePacer, KEEPALIVE},
            schedule::IdrScheduler,
        };
        let t0 = Instant::now();
        let mut encoder = FramePacer::new(
            30,
            KEEPALIVE,
            IdrScheduler::new(120, Duration::from_secs(1)),
        );
        encoder.set_receivers(true);
        let mut bucket = TokenBucket::new(pacing);
        let packets = |bytes: usize| std::iter::repeat_n(1_200, bytes.div_ceil(1_200));
        // (published, bytes, IDR) not yet taken by the session; the one it is sending
        let mut queue: VecDeque<(Duration, usize, bool)> = VecDeque::new();
        let mut sending: Option<(Duration, Duration)> = None;
        let mut out = Overproduction {
            packets: Vec::new(),
            encodes: Vec::new(),
            skipped: 0,
            late: 0,
        };
        let (mut next_capture, mut last_idr) = (Duration::ZERO, 0);
        for ms in 0..40_000u64 {
            let now = Duration::from_millis(ms);
            if now >= next_capture {
                encoder.frame_arrived(now);
                next_capture += Duration::from_secs(1) / 60;
            }
            if sending.is_some_and(|(_, done)| now >= done) {
                sending = None;
            }
            // The session's slot: the frame it is sending, else the oldest one waiting
            let oldest = sending
                .map(|(published, _)| published)
                .or(queue.front().map(|f| f.0));
            let wait = oldest.map_or(Duration::ZERO, |published| now - published);
            if let Some(encode) = encoder.poll_under(now, wait) {
                let bytes = if encode.idr { 87_000 } else { 12_500 };
                queue.push_back((now, bytes, encode.idr));
                out.encodes.push(now);
            }
            if sending.is_none()
                && let Some((published, bytes, idr)) = queue.pop_front()
            {
                if idr {
                    last_idr = bytes;
                } else if now - published > queue_limit(Some(pacing), last_idr) {
                    out.late += 1;
                }
                let times = bucket.schedule(t0 + now, packets(bytes), idr);
                for (i, at) in times.iter().enumerate() {
                    let size = 1_200.min(bytes - i * 1_200);
                    out.packets.push((*at - t0, size, idr));
                }
                sending = Some((published, *times.last().expect("packets") - t0));
            }
        }
        out.skipped = encoder.skipped();
        out
    }

    #[cfg(feature = "vaapi")]
    #[test]
    fn test_an_overproducing_encoder_loses_frames_not_the_link() {
        let target = 1_500_000.0;
        let pacing = Pacing::for_stream(1_500_000, 30, DEFAULT_PACER_FACTOR);
        let run = overproducing_encoder(pacing);
        // Every 10 s window after the first 5 s: at most 1.35 x the target, plus what the
        // keyframes' boost adds (a keyframe's bytes x (1 - sustained / boost): the part sent
        // faster than the sustained rate)
        let boost_share = 1.0 - pacing.bytes_per_second / pacing.keyframe_bytes_per_second;
        for start in (5..=30).map(Duration::from_secs) {
            let window = run
                .packets
                .iter()
                .filter(|p| p.0 >= start && p.0 < start + Duration::from_secs(10));
            let bits: f64 = window.clone().map(|p| p.1 as f64 * 8.0).sum();
            let boost: f64 = window
                .filter(|p| p.2)
                .map(|p| p.1 as f64 * 8.0 * boost_share)
                .sum();
            assert!(
                bits - boost <= 1.35 * target * 10.0,
                "from {start:?}: {:.0} kbit/s, {:.0} of it the boost",
                bits / 10_000.0,
                boost / 10_000.0
            );
            // ...and the link is used: the queue is never empty for long
            assert!(
                bits >= 1.2 * target * 10.0,
                "from {start:?}: {:.0} kbit/s",
                bits / 10_000.0
            );
        }
        // The excess became fewer frames: the encoder skipped, ~19 fps instead of 30
        let late_encodes = run
            .encodes
            .iter()
            .filter(|t| **t >= Duration::from_secs(5))
            .count();
        let fps = late_encodes as f64 / 35.0;
        assert!(run.skipped > 100, "{}", run.skipped);
        assert!((15.0..25.0).contains(&fps), "{fps:.1} fps");
        // ...not frames dropped by the session (no keyframe requests, no PLI cycle)
        assert_eq!(run.late, 0);
        // At the old 2 x the same encoder kept ~2.9 Mbit/s going (A and E2 on 2026-12-15: a
        // steady ~3000 kbit/s at the 1.5 Mbit/s floor)
        let old = overproducing_encoder(Pacing::for_stream(1_500_000, 30, 2.0));
        let bits: f64 = old
            .packets
            .iter()
            .filter(|p| p.0 >= Duration::from_secs(5) && p.0 < Duration::from_secs(15))
            .map(|p| p.1 as f64 * 8.0)
            .sum();
        assert!(bits > 1.8 * target * 10.0, "{:.0} kbit/s", bits / 10_000.0);
    }

    #[test]
    fn test_a_rate_change_reshapes_the_bucket_without_losing_packets() {
        let t0 = Instant::now();
        let mut b = bucket(); // 1000 B/s, 100 B
        let first = b.schedule(t0, [50, 50, 50, 50], false);
        assert_eq!(offsets(t0, &first), [0, 0, 50, 100]);
        // Half the rate and a smaller bucket: the next packets follow the new rate
        b.set_pacing(Pacing::flat(500.0, 40.0));
        let second = b.schedule(t0, [50, 50, 50], false);
        assert_eq!(second.len(), 3, "every packet gets a time");
        assert!(second[0] >= first[3], "after the ones already scheduled");
        // The bucket holds at most 40 B now: each 50 B packet waits for a full one (40 B),
        // 80 ms at 500 B/s
        assert_eq!(offsets(t0, &second), [180, 260, 340]);
        // A faster rate again: tokens kept, spacing shortens
        b.set_pacing(Pacing::flat(2000.0, 100.0));
        let third = b.schedule(t0, [50, 50], false);
        // Empty at 340 ms: 25 ms per 50 B at 2000 B/s
        assert_eq!(offsets(t0, &third), [365, 390]);
    }

    #[test]
    fn test_what_fits_the_bucket_leaves_at_once() {
        let t0 = Instant::now();
        let mut b = bucket();
        assert_eq!(offsets(t0, &b.schedule(t0, [40, 60], false)), [0, 0]);
    }

    #[test]
    fn test_a_burst_is_spread_at_the_rate() {
        let t0 = Instant::now();
        let mut b = bucket();
        // 100 from the full bucket, then 50 bytes every 50 ms
        assert_eq!(
            offsets(t0, &b.schedule(t0, [50, 50, 50, 50, 50], false)),
            [0, 0, 50, 100, 150]
        );
        // The next frame 10 ms after the last packet: 10 bytes in the bucket
        let next = b.schedule(t0 + 160 * MS, [50], false);
        assert_eq!(offsets(t0, &next), [200]);
    }

    #[test]
    fn test_the_bucket_refills_while_idle_up_to_its_depth() {
        let t0 = Instant::now();
        let mut b = bucket();
        b.schedule(t0, [100], false);
        // 10 s later it is full again, not 10000 bytes deep
        let later = t0 + 10_000 * MS;
        assert_eq!(
            offsets(t0, &b.schedule(later, [100, 100], false)),
            [10_000, 10_100]
        );
    }

    #[test]
    fn test_a_packet_larger_than_the_bucket_waits_for_a_full_one() {
        let t0 = Instant::now();
        let mut b = bucket();
        assert_eq!(offsets(t0, &b.schedule(t0, [500, 500], false)), [0, 100]);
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
