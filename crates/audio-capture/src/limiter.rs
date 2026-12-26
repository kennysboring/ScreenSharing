//! Keeps the mix below full scale. Each program plays up to 1.0, and PipeWire only adds them: two
//! loud ones pass it, and cutting what is above (which is what a player does) crackles.
//!
//! It looks [`AHEAD`] samples ahead and turns the volume down before the peak comes, both channels
//! together, then slowly up again. Below the [`CEILING`] the sound goes through as it is.

use crate::hold::{CHANNELS, RATE};
use std::collections::VecDeque;

/// -1 dB: what comes out of Opus goes a little above what went in.
pub const CEILING: f32 = 0.89;
/// 5 ms of each channel.
const AHEAD: usize = RATE as usize / 200;
/// How long the sound is held back, in samples of each channel.
pub const DELAY: usize = AHEAD - 1;
/// The volume comes back up with this time constant, in samples: 200 ms.
const RELEASE: f64 = RATE as f64 / 5.0;

#[derive(Debug)]
pub struct Limiter {
    /// The sound held back
    delayed: VecDeque<[f32; CHANNELS]>,
    /// Samples so far
    count: u64,
    /// The lowest gain that each of the last [`AHEAD`] samples needs: only those that a later one
    /// does not go under, with their numbers
    needed: VecDeque<(u64, f64)>,
    /// The gain with the release, before it is smoothed
    released: f64,
    /// The last [`AHEAD`] of them, and their sum: their mean is the gain. Each one is no higher
    /// than what the sample now coming out needs, so neither is the mean
    smoothed: VecDeque<f64>,
    sum: f64,
}

impl Default for Limiter {
    fn default() -> Self {
        Self {
            delayed: std::iter::repeat_n([0.0; CHANNELS], DELAY).collect(),
            count: 0,
            needed: VecDeque::new(),
            released: 1.0,
            smoothed: std::iter::repeat_n(1.0, AHEAD).collect(),
            sum: AHEAD as f64,
        }
    }
}

impl Limiter {
    /// `samples`, interleaved, become the ones [`DELAY`] before them, none above the
    /// [`CEILING`].
    pub fn process(&mut self, samples: &mut [f32]) {
        let (samples, _) = samples.as_chunks_mut::<CHANNELS>();
        for sample in samples {
            let gain = self.gain(sample);
            self.delayed.push_back(*sample);
            let out = self.delayed.pop_front().unwrap_or_default();
            // Exactly as it came while there is nothing to turn down
            *sample = if gain > 1.0 - 1e-9 {
                out
            } else {
                out.map(|s| (f64::from(s) * gain) as f32)
            };
        }
    }

    /// The gain of the sample that comes out when `sample` goes in.
    fn gain(&mut self, sample: &[f32; CHANNELS]) -> f64 {
        let peak = sample.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
        let needs = f64::from(CEILING / peak.max(CEILING));
        while self.needed.back().is_some_and(|(_, gain)| *gain >= needs) {
            self.needed.pop_back();
        }
        self.needed.push_back((self.count, needs));
        self.count += 1;
        while self
            .needed
            .front()
            .is_some_and(|(n, _)| n + (AHEAD as u64) < self.count)
        {
            self.needed.pop_front();
        }
        let lowest = self.needed.front().map_or(1.0, |(_, gain)| *gain);
        let up = self.released + (1.0 - self.released) / RELEASE;
        // Close enough to all the way up is all the way up
        let up = if up > 1.0 - 1e-4 { 1.0 } else { up };
        self.released = lowest.min(up);
        self.smoothed.push_back(self.released);
        self.sum += self.released - self.smoothed.pop_front().unwrap_or(1.0);
        self.sum / AHEAD as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    /// Tones of `(frequency, amplitude)`, the same in both channels.
    fn tones(tones: &[(f64, f64)], count: usize) -> Vec<f32> {
        (0..count)
            .map(|n| {
                let t = n as f64 / f64::from(RATE);
                tones.iter().map(|(f, a)| a * (TAU * f * t).sin()).sum()
            })
            .flat_map(|s: f64| [s as f32; CHANNELS])
            .collect()
    }

    /// In pieces of 20 ms, as in the stream.
    fn limited(samples: &[f32]) -> Vec<f32> {
        let mut limiter = Limiter::default();
        let mut out = samples.to_vec();
        out.chunks_mut(1920).for_each(|c| limiter.process(c));
        out
    }

    /// The amplitude of `freq` in the left channel.
    fn level(samples: &[f32], freq: f64) -> f64 {
        let count = samples.len() / CHANNELS;
        let (mut re, mut im, mut weight) = (0.0, 0.0, 0.0);
        for (n, sample) in samples.chunks(CHANNELS).enumerate() {
            let window = 0.5 - 0.5 * (TAU * n as f64 / count as f64).cos();
            let angle = TAU * freq * n as f64 / f64::from(RATE);
            re += f64::from(sample[0]) * window * angle.cos();
            im += f64::from(sample[0]) * window * angle.sin();
            weight += window;
        }
        2.0 * re.hypot(im) / weight
    }

    #[test]
    fn test_sound_below_the_ceiling_goes_through_as_it_is() {
        let sound = tones(&[(440.0, 0.5), (1000.0, 0.38)], 48_000);
        let out = limited(&sound);
        assert!(out[..DELAY * CHANNELS].iter().all(|s| *s == 0.0));
        assert_eq!(
            out[DELAY * CHANNELS..],
            sound[..sound.len() - DELAY * CHANNELS]
        );
    }

    #[test]
    fn test_several_loud_programs_stay_below_the_ceiling_without_crackling() {
        // Three programs at full scale: up to 3.0
        let programs = [(440.0, 1.0), (1000.0, 1.0), (2500.0, 1.0)];
        let sound = tones(&programs, 96_000);
        let out = limited(&sound);
        let peak = out.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
        assert!(peak <= CEILING + 1e-6 && peak > 0.8, "{peak}");
        let cut: Vec<f32> = sound.iter().map(|s| s.clamp(-1.0, 1.0)).collect();
        // Crackling is sound that none of them plays: here, what two of them make together
        let second = &out[96_000..];
        let programs = level(second, 440.0);
        assert!(programs > 0.25, "{programs}");
        for foreign in [1560.0, 4000.0, 2120.0, 1320.0] {
            let (ours, cut) = (level(second, foreign), level(&cut[96_000..], foreign));
            assert!(ours < 0.003 * programs, "{foreign} Hz: {ours}");
            assert!(ours * 20.0 < cut, "{foreign} Hz: {ours}, {cut} by cutting");
        }
    }

    #[test]
    fn test_the_volume_moves_in_small_steps() {
        // A quiet tone, a loud program for 0.5 s, and the quiet tone again
        let quiet = tones(&[(440.0, 0.3)], 96_000);
        let mut sound = quiet.clone();
        let loud = tones(&[(97.0, 1.7)], 24_000);
        for (s, l) in sound[48_000..].iter_mut().zip(&loud) {
            *s += l;
        }
        let out = limited(&sound);
        let gains: Vec<f64> = sound
            .chunks(CHANNELS)
            .zip(out[DELAY * CHANNELS..].chunks(CHANNELS))
            .map(|(sound, out)| (sound[0].abs() > 0.01).then(|| f64::from(out[0] / sound[0])))
            .scan(1.0, |last, gain| {
                *last = gain.unwrap_or(*last);
                Some(*last)
            })
            .collect();
        // At most from all to nothing in 5 ms, over the few samples near 0 left out above
        let step = gains
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f64::max);
        assert!(step < 5.0 / AHEAD as f64, "{step}");
        assert!(gains.iter().fold(1.0, |a: f64, b| a.min(*b)) < 0.5);
        assert!(gains[gains.len() - 1] > 0.9, "back up, 0.75 s later");
    }

    #[test]
    fn test_one_loud_channel_turns_both_down() {
        // Else the sound would move to the other side
        let mut sound: Vec<f32> = [2.0, 0.5].repeat(4800);
        Limiter::default().process(&mut sound);
        let [left, right] = [sound[9000], sound[9001]];
        assert!((left / right - 4.0).abs() < 1e-3, "{left}, {right}");
        assert!(left <= CEILING + 1e-6);
    }

    #[test]
    fn test_a_huge_sample_does_not_silence_the_rest() {
        let mut sound = tones(&[(440.0, 0.5)], 96_000);
        sound[1000] = 1e30;
        let out = limited(&sound);
        assert!(out.iter().all(|s| s.abs() <= CEILING + 1e-6));
        assert!(level(&out[96_000..], 440.0) > 0.45);
    }
}
