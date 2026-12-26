//! The stream's sound: the captured blocks in, an Opus packet every 20 ms out.
//!
//! No in-band FEC: it makes Opus use its voice mode, at any rate, and music suffers.

use crate::{
    frames::{Framer, time_of},
    hold::{Block, RATE},
    limiter::{DELAY, Limiter},
};
use opus::{Application, Bitrate, Channels};
use std::time::Duration;

/// Of the packets alone: each one takes about 50 bytes more on the wire (20 kbit/s).
pub const BITS_PER_SECOND: i32 = 96_000;
/// What libopus advises to leave for a packet.
const MAX_PACKET: usize = 4000;

/// 20 ms of sound.
#[derive(Debug, Clone, PartialEq)]
pub struct Packet {
    /// When what plays at its start was captured, on CLOCK_MONOTONIC. The limiter's and the
    /// codec's delays are taken off: they move the sound to a later sample
    pub at: Duration,
    /// Samples of each channel before it since the start: the RTP timestamp, without its base.
    /// It jumps where a stall was skipped
    pub position: u64,
    pub data: Vec<u8>,
}

pub struct Encoder {
    framer: Framer,
    limiter: Limiter,
    opus: opus::Encoder,
    delay: Duration,
}

impl Encoder {
    /// The first packet's sound is captured at `start`, on CLOCK_MONOTONIC.
    pub fn new(start: Duration) -> Result<Self, opus::Error> {
        let mut opus = opus::Encoder::new(RATE, Channels::Stereo, Application::Audio)?;
        opus.set_bitrate(Bitrate::Bits(BITS_PER_SECOND))?;
        let lookahead = opus.get_lookahead()?.max(0) as usize;
        Ok(Self {
            framer: Framer::new(start),
            limiter: Limiter::default(),
            opus,
            delay: time_of(DELAY + lookahead),
        })
    }

    pub fn push(&mut self, block: &Block, now: Duration) {
        self.framer.push(block, now);
    }

    /// The next packet, if it is time. Call until there is none, every 10 ms or so, with or
    /// without new blocks: silence goes out too.
    pub fn poll(&mut self, now: Duration) -> Result<Option<Packet>, opus::Error> {
        let Some(mut frame) = self.framer.poll(now) else {
            return Ok(None);
        };
        self.limiter.process(&mut frame.samples);
        Ok(Some(Packet {
            at: frame.at.saturating_sub(self.delay),
            position: frame.position,
            data: self.opus.encode_vec_float(&frame.samples, MAX_PACKET)?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{frames::FRAME_SAMPLES, hold::CHANNELS};
    use std::f64::consts::TAU;

    const START: Duration = Duration::from_secs(100);

    /// `seconds` of `sound(sample number)`, given in blocks of 1024 as PipeWire does.
    fn encode(seconds: usize, sound: impl Fn(usize) -> f32) -> Vec<Packet> {
        let mut encoder = Encoder::new(START).unwrap();
        let mut packets = Vec::new();
        for n in 0..seconds * 48_000 / 1024 {
            let at = START + time_of(n * 1024);
            let samples = (n * 1024..(n + 1) * 1024)
                .flat_map(|n| [sound(n); CHANNELS])
                .collect();
            let now = at + Duration::from_millis(45);
            encoder.push(&Block { at, samples }, now);
            while let Some(packet) = encoder.poll(now).unwrap() {
                packets.push(packet);
            }
        }
        packets
    }

    fn decode(packets: &[Packet]) -> Vec<f32> {
        let mut decoder = opus::Decoder::new(RATE, Channels::Stereo).unwrap();
        let mut sound = Vec::new();
        for packet in packets {
            let mut frame = [0.0; FRAME_SAMPLES * CHANNELS];
            let count = decoder.decode_float(&packet.data, &mut frame, false);
            assert_eq!(count.unwrap(), FRAME_SAMPLES);
            sound.extend(frame);
        }
        sound
    }

    /// Full of everything: what costs the most.
    fn noise(n: usize) -> f32 {
        let mut x = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        ((x >> 40) as f32 / (1u32 << 24) as f32 - 0.5) * 0.8
    }

    #[test]
    fn test_packets_are_20_ms_stereo_full_band_at_96_kbits() {
        let packets = encode(10, noise);
        assert!((495..=500).contains(&packets.len()), "{}", packets.len());
        for (n, packet) in packets.iter().enumerate() {
            // RFC 6716 3.1: configuration 31 (CELT, full band, 20 ms), stereo, one frame
            assert_eq!(packet.data[0], 31 << 3 | 1 << 2, "packet {n}");
            assert_eq!(packet.position, (n * FRAME_SAMPLES) as u64);
        }
        let bytes: usize = packets.iter().map(|p| p.data.len()).sum();
        let rate = bytes as f64 * 8.0 / (packets.len() as f64 * 0.02);
        assert!((90_000.0..=100_000.0).contains(&rate), "{rate} bit/s");
        let largest = packets.iter().map(|p| p.data.len()).max().unwrap();
        assert!(largest < 1100, "{largest} bytes: one RTP packet each");
    }

    #[test]
    fn test_silence_costs_next_to_nothing() {
        let packets = encode(2, |_| 0.0);
        assert!(packets.iter().all(|p| p.data.len() <= 3));
        // And without a single block
        let mut encoder = Encoder::new(START).unwrap();
        let packet = encoder.poll(START + Duration::from_millis(120)).unwrap();
        assert!(packet.unwrap().data.len() <= 3);
    }

    #[test]
    fn test_the_capture_time_of_what_comes_out_is_right() {
        // A click at a known moment, found again in the decoded sound
        let click = 30_000;
        let packets = encode(2, |n| if n == click { 0.8 } else { 0.0 });
        let sound = decode(&packets);
        let (found, _) = sound
            .iter()
            .step_by(CHANNELS)
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .unwrap();
        let packet = &packets[found / FRAME_SAMPLES];
        let at = packet.at + time_of(found % FRAME_SAMPLES);
        let off = at.abs_diff(START + time_of(click));
        assert!(off < Duration::from_micros(100), "{off:?} off");
    }

    #[test]
    fn test_two_loud_programs_come_out_clean() {
        let tone = |n: usize, f: f64| (TAU * f * n as f64 / 48_000.0).sin();
        let packets = encode(4, |n| (tone(n, 440.0) + tone(n, 1000.0)) as f32);
        let sound = decode(&packets);
        let peak = sound.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
        assert!(peak < 1.0, "{peak}: the player would cut it");
        assert!(peak > 0.8, "{peak}");
    }
}
