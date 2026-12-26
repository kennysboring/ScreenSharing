//! Cuts the captured sound into frames of [`FRAME`], one after the other without a hole: Opus
//! takes them so, and a viewer's player makes sound up where a packet is missing.
//!
//! The capture gives blocks of any size, and none while no program plays or while it throws sound
//! away. Where there is none, silence goes in. Two clocks meet here: the samples are counted by
//! the sound card's, the blocks are timed by CLOCK_MONOTONIC, and one runs a little faster. So the
//! samples are never touched to follow the time, which would click: a frame says both how many
//! samples came before it and when it was captured, and the sender reports tie the two.
//!
//! Pure: the caller brings the blocks and the clock.

use crate::hold::{Block, CHANNELS, RATE};
use std::{collections::VecDeque, time::Duration};

pub const FRAME: Duration = Duration::from_millis(20);
/// Samples of each channel in a frame.
pub const FRAME_SAMPLES: usize = RATE as usize / 50;

/// A frame still missing sound this long after its end is completed with silence. A block comes
/// once PipeWire's cycle is over (43 ms for its longest, 2048 samples) and the hold (20-30 ms).
const LATE: Duration = Duration::from_millis(100);
/// Frames older than this are not sent: after a stall, the sound goes on from now, not late.
const TOO_OLD: Duration = Duration::from_millis(200);
/// A block this close to the end of the one before goes right after it: the clock's jitter. After
/// silence there is nothing to go after, and it goes to its exact place.
const JITTER: Duration = Duration::from_millis(10);
/// How much of each block's difference moves the time of the samples: 1/this.
const FOLLOW: i64 = 16;

/// [`FRAME_SAMPLES`] of each of the [`CHANNELS`], interleaved.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// When its first sample was captured, on CLOCK_MONOTONIC
    pub at: Duration,
    /// Samples of each channel before it since the start: the RTP timestamp, without its base
    pub position: u64,
    pub samples: Vec<f32>,
}

#[derive(Debug)]
pub struct Framer {
    /// Sound not in a frame yet, interleaved
    samples: VecDeque<f32>,
    /// Of the first sample in `samples`, or of the next to come
    at: Duration,
    position: u64,
    /// The last sample is a block's, not silence put in nor one thrown away
    in_sound: bool,
}

/// `time` in samples of each channel.
fn samples_in(time: Duration) -> usize {
    ((time.as_nanos() * u128::from(RATE) + 500_000_000) / 1_000_000_000) as usize
}

/// How long `samples` of each channel take.
pub(crate) fn time_of(samples: usize) -> Duration {
    Duration::from_nanos(samples as u64 * 1_000_000_000 / u64::from(RATE))
}

impl Framer {
    /// The first frame is captured at `start`.
    pub fn new(start: Duration) -> Self {
        Self {
            samples: VecDeque::new(),
            at: start,
            position: 0,
            in_sound: false,
        }
    }

    pub fn push(&mut self, block: &Block, now: Duration) {
        self.drop_old(now);
        // A time that cannot be: nothing tells where it goes
        if block.at > now + JITTER {
            return;
        }
        let mut sound = &block.samples[..block.samples.len() / CHANNELS * CHANNELS];
        let end = self.at + time_of(self.samples.len() / CHANNELS);
        let jitter = if self.in_sound {
            JITTER
        } else {
            Duration::ZERO
        };
        if block.at > end + jitter {
            let missing = samples_in(block.at - end) * CHANNELS;
            self.samples.extend(std::iter::repeat_n(0.0, missing));
        } else if end > block.at + jitter {
            // Late: its place has gone out, or part of it
            let gone = samples_in(end - block.at) * CHANNELS;
            sound = sound.get(gone..).unwrap_or_default();
        } else if !sound.is_empty() {
            let difference = block.at.as_nanos() as i64 - end.as_nanos() as i64;
            self.at = Duration::from_nanos(
                (self.at.as_nanos() as i64 + difference / FOLLOW).max(0) as u64,
            );
        }
        // A program can play what is not a number, and it would spread to all that follows
        let finite = |sample: &f32| if sample.is_finite() { *sample } else { 0.0 };
        self.samples.extend(sound.iter().map(finite));
        self.in_sound |= !sound.is_empty();
    }

    /// The next frame, if it is whole or its time to be is over. Call until there is none, every
    /// 10 ms or so: silence goes out by the clock.
    pub fn poll(&mut self, now: Duration) -> Option<Frame> {
        self.drop_old(now);
        let length = FRAME_SAMPLES * CHANNELS;
        if self.samples.len() < length {
            if now < self.at + FRAME + LATE {
                return None;
            }
            self.samples.resize(length, 0.0);
            self.in_sound = false;
        }
        let frame = Frame {
            at: self.at,
            position: self.position,
            samples: self.samples.drain(..length).collect(),
        };
        self.advance();
        Some(frame)
    }

    fn drop_old(&mut self, now: Duration) {
        while now.saturating_sub(self.at) > TOO_OLD {
            let length = (FRAME_SAMPLES * CHANNELS).min(self.samples.len());
            self.samples.drain(..length);
            self.in_sound &= !self.samples.is_empty();
            self.advance();
        }
    }

    fn advance(&mut self) {
        self.at += FRAME;
        self.position += FRAME_SAMPLES as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// `count` samples of each channel, numbered from `first`.
    fn block(at: Duration, first: usize, count: usize) -> Block {
        Block {
            at,
            samples: (first..first + count)
                .flat_map(|n| [n as f32, -(n as f32)])
                .collect(),
        }
    }

    fn silence(frame: &Frame) -> usize {
        frame.samples.iter().filter(|s| **s == 0.0).count() / CHANNELS
    }

    fn all(framer: &mut Framer, now: Duration) -> Vec<Frame> {
        std::iter::from_fn(|| framer.poll(now)).collect()
    }

    #[test]
    fn test_blocks_of_any_size_become_frames_in_order() {
        let start = ms(5000);
        let mut framer = Framer::new(start);
        let (mut frames, mut sent) = (Vec::new(), 0);
        for count in [1024, 256, 1, 2048, 960, 511].into_iter().cycle().take(60) {
            let at = start + time_of(sent);
            // The numbers start at 1: a 0 would be silence
            framer.push(&block(at, sent + 1, count), at + ms(40));
            sent += count;
            frames.extend(all(&mut framer, at + ms(40)));
        }
        assert_eq!(frames.len(), sent / FRAME_SAMPLES);
        for (n, frame) in frames.iter().enumerate() {
            assert_eq!(frame.position, (n * FRAME_SAMPLES) as u64);
            assert!(frame.at.abs_diff(start + FRAME * n as u32) < Duration::from_micros(1));
            let first = n * FRAME_SAMPLES + 1;
            assert_eq!(frame.samples, block(ms(0), first, FRAME_SAMPLES).samples);
        }
    }

    #[test]
    fn test_a_sound_card_off_the_clock_loses_and_adds_no_sample() {
        // 300 ppm either way for 10 minutes (180 ms in all), more than a bad crystal, and 2 ms of
        // jitter
        for ppm in [-300.0, 300.0] {
            let mut framer = Framer::new(ms(1000));
            let mut next = 1u64;
            let mut worst = Duration::ZERO;
            for n in 0..(600 * 48_000 / 1024) {
                let truth = |sample: u64| {
                    ms(1000) + Duration::from_secs_f64(sample as f64 / 48_000.0 * (1.0 + ppm / 1e6))
                };
                let at = truth(n * 1024) + ms([0, 2, 1][n as usize % 3]);
                let samples = vec![0.5; 2048];
                framer.push(&Block { at, samples }, at + ms(40));
                while let Some(frame) = framer.poll(at + ms(40)) {
                    assert!(frame.samples.iter().all(|s| *s == 0.5), "silence put in");
                    worst = worst.max(frame.at.abs_diff(truth(frame.position)));
                    next = frame.position + FRAME_SAMPLES as u64;
                }
            }
            // All but what is not a whole frame came out
            assert!(600 * 48_000 - next < 1024 + 960 + 2, "{next}");
            assert!(worst < ms(3), "{worst:?} off");
        }
    }

    #[test]
    fn test_silence_goes_out_by_the_clock_while_nothing_plays() {
        let mut framer = Framer::new(ms(0));
        assert_eq!(framer.poll(ms(119)), None);
        let mut frames = Vec::new();
        for now in (120..1120).step_by(10) {
            frames.extend(all(&mut framer, ms(now)));
        }
        assert_eq!(frames.len(), 50, "20 ms each, for 1 s");
        for (n, frame) in frames.iter().enumerate() {
            assert_eq!(frame.at, FRAME * n as u32);
            assert_eq!(silence(frame), FRAME_SAMPLES);
        }
    }

    #[test]
    fn test_a_hole_is_silence_of_its_length_and_the_sound_after_it_in_its_place() {
        let mut framer = Framer::new(ms(0));
        framer.push(&block(ms(0), 1, 480), ms(40));
        // 10 ms of sound, 25 ms of nothing, then sound
        framer.push(&block(ms(35), 1000, 1200), ms(70));
        let frames = all(&mut framer, ms(70));
        assert_eq!(frames.len(), 3);
        assert_eq!(silence(&frames[0]), 480);
        assert_eq!(silence(&frames[1]), 720, "until 35 ms");
        assert_eq!(frames[1].samples[720 * CHANNELS], 1000.0);
        assert_eq!(silence(&frames[2]), 0);
    }

    #[test]
    fn test_sound_whose_place_went_out_is_thrown_away() {
        let mut framer = Framer::new(ms(0));
        assert_eq!(all(&mut framer, ms(120)).len(), 1);
        // All of it is before 20 ms
        framer.push(&block(ms(0), 1, 480), ms(121));
        assert_eq!(all(&mut framer, ms(121)), []);
        // From 5 ms to 40 ms: the first 15 went out
        framer.push(&block(ms(5), 1, 1680), ms(122));
        let frames = all(&mut framer, ms(122));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].at, ms(20));
        assert_eq!(frames[0].samples[0], 721.0);
    }

    #[test]
    fn test_after_a_stall_the_sound_goes_on_from_now() {
        let mut framer = Framer::new(ms(0));
        framer.push(&block(ms(0), 1, 960), ms(40));
        assert_eq!(all(&mut framer, ms(40)).len(), 1);
        // The thread stops for 2 s; the blocks waited, 21 ms each
        for n in 0..90 {
            framer.push(&block(ms(20) + time_of(n * 1024), 1, 1024), ms(2000));
        }
        let frames = all(&mut framer, ms(2000));
        assert!(frames[0].at >= ms(1800), "{:?}", frames[0].at);
        assert!(frames.len() <= 10, "{} at once", frames.len());
        // The time that was skipped shows in the RTP timestamp
        assert_eq!(frames[0].position, frames[0].at.as_millis() as u64 * 48);
    }

    #[test]
    fn test_broken_blocks_do_no_harm() {
        let mut framer = Framer::new(ms(1000));
        let mut push = |at, samples| framer.push(&Block { at, samples }, ms(1000));
        push(ms(0), vec![0.5; 9]); // no time
        push(ms(900_000), vec![0.5; 9]); // the future
        push(ms(1000), vec![]);
        push(ms(1000), vec![f32::NAN, 0.5, f32::INFINITY, 0.5, 0.5]); // half a sample over
        let frame = framer.poll(ms(1120)).expect("a frame");
        assert_eq!(frame.samples[..6], [0.0, 0.5, 0.0, 0.5, 0.0, 0.0]);
    }
}
