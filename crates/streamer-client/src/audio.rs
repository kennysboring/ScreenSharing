//! The stream's sound: from its source to each session's second track.
//!
//! It has its own task and does not go through the video's pacer: a packet leaves as soon as it
//! comes, one every 20 ms of about 300 bytes. Nothing resends it (no NACK in the offer): by the
//! time a resend came, the sound would have played. Nor does it count in what the rate controller
//! follows, which is the video alone (see `feedback`).

use crate::transmission::PART_LIMIT;
use crate::video::{CaptureClock, Ending, Presence, SinkError, end_message, write_error};
use bytes::Bytes;
use rtc::rtp::{Header, Packet};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{broadcast, mpsc::Receiver};
use webrtc::media_stream::track_local::{TrackLocal, static_rtp::TrackLocalStaticRTP};

/// Opus's RTP clock, whatever the sound's own rate (RFC 7587 4.1).
pub const CLOCK_RATE: u32 = 48_000;
/// RFC 7587 7: always 2 in the SDP. Whether the sound is stereo is in the packets.
pub const RTPMAP_CHANNELS: u16 = 2;
/// The payload type browsers use for Opus; any free one would do.
pub const PAYLOAD_TYPE: u8 = 111;
/// `sprop-stereo`: what is sent is stereo. The rest says what could be received, which is
/// nothing: they are the values browsers use, so that the codecs match. For the viewer to play
/// stereo, `stereo=1` has to be in the answer too (the page adds it: Chrome plays mono without).
pub const FMTP: &str = "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1";

/// Packets a session can fall behind before the oldest are thrown away: 200 ms. Late sound is
/// not worth sending.
#[cfg_attr(not(feature = "audio"), allow(dead_code))]
pub const CHANNEL_CAPACITY: usize = 10;

/// 20 ms of sound, in Opus.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioPacket {
    /// When what plays at its start was captured, on the source's clock
    pub at: Duration,
    /// Samples of each channel before it: its RTP timestamp, without the base
    pub position: u64,
    pub data: Bytes,
}

/// What a session needs from the shared source of the sound.
#[derive(Clone)]
pub struct AudioSource {
    packets: broadcast::Sender<AudioPacket>,
    clock: CaptureClock,
}

impl AudioSource {
    /// `clock`: the time now on the clock of the packets' `at`. Its origin can be any, the video's
    /// or another: the sender reports tie each stream to the wall clock by its own.
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    pub fn new(packets: broadcast::Sender<AudioPacket>, clock: CaptureClock) -> Self {
        Self { packets, clock }
    }

    pub fn clock(&self) -> CaptureClock {
        Arc::clone(&self.clock)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AudioPacket> {
        self.packets.subscribe()
    }
}

/// The threads of a transmission's sound. Dropped, they end a moment later, unwatched.
#[derive(Default)]
pub struct SoundThreads {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl SoundThreads {
    /// What the threads look at, often: set, they end.
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    pub fn spawn(
        &mut self,
        name: &str,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        let thread = std::thread::Builder::new().name(name.to_owned());
        self.threads.push(thread.spawn(run)?);
        Ok(())
    }

    /// Ends them all, within [`PART_LIMIT`].
    pub async fn stop(mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Relaxed);
        let ended = async {
            while !self.threads.iter().all(|thread| thread.is_finished()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        if tokio::time::timeout(PART_LIMIT, ended).await.is_err() {
            return Err("the sound's capture did not stop in time".to_owned());
        }
        for thread in std::mem::take(&mut self.threads) {
            // Finished: this does not wait. A panic was printed as it happened
            let _ = thread.join();
        }
        Ok(())
    }
}

impl Drop for SoundThreads {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Which RTP timestamp goes with which capture time: those of the last packet. Not fixed as the
/// video's: the timestamps count the sound card's samples, and its clock drifts from ours.
#[derive(Debug, Clone, Copy)]
pub struct AudioClock {
    timestamp: u32,
    at: Duration,
}

impl AudioClock {
    /// The RTP timestamp of what is captured at `time`, before or after the last packet.
    pub fn at(&self, time: Duration) -> u32 {
        let ticks = |d: Duration| (d.as_nanos() * u128::from(CLOCK_RATE) / 1_000_000_000) as u32;
        if time >= self.at {
            self.timestamp.wrapping_add(ticks(time - self.at))
        } else {
            self.timestamp.wrapping_sub(ticks(self.at - time))
        }
    }
}

/// Set with each packet of the session, read by its sender reports.
pub type SharedAudioClock = Arc<Mutex<Option<AudioClock>>>;

/// Turns the packets into one session's RTP: each is one RTP packet.
pub struct AudioStamper {
    ssrc: u32,
    payload_type: u8,
    next_sequence: u16,
    timestamp_base: u32,
    clock: SharedAudioClock,
}

impl AudioStamper {
    /// `first_sequence` and `timestamp_base` should be random (RFC 3550 5.1).
    pub fn new(
        ssrc: u32,
        payload_type: u8,
        first_sequence: u16,
        timestamp_base: u32,
        clock: SharedAudioClock,
    ) -> Self {
        Self {
            ssrc,
            payload_type,
            next_sequence: first_sequence,
            timestamp_base,
            clock,
        }
    }

    pub fn packetize(&mut self, packet: AudioPacket) -> Packet {
        // Wraps after about a day
        let timestamp = self.timestamp_base.wrapping_add(packet.position as u32);
        if let Ok(mut clock) = self.clock.lock() {
            *clock = Some(AudioClock {
                timestamp,
                at: packet.at,
            });
        }
        let sequence_number = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        Packet {
            header: Header {
                version: 2,
                payload_type: self.payload_type,
                sequence_number,
                timestamp,
                ssrc: self.ssrc,
                ..Default::default()
            },
            payload: packet.data,
        }
    }
}

/// Once the connection is up, sends the source's packets to the session's audio track until the
/// session ends. If it does not come up, the video's task is the one that says so.
pub fn start_session_audio(
    track: Arc<TrackLocalStaticRTP>,
    mut stamper: AudioStamper,
    mut connected_rx: Receiver<()>,
    source: AudioSource,
    presence: Presence,
    ending: Ending,
) {
    tokio::spawn(async move {
        // However long it takes, as the video's
        if connected_rx.recv().await.is_none() {
            return;
        }
        let mut packets = source.subscribe();
        // Holding a sender here would keep the channel from ever closing
        drop(source);
        println!("audio: sending");
        let result: Result<(), SinkError> = loop {
            match packets.recv().await {
                Ok(_) if presence.is_away() => {}
                Ok(packet) => {
                    if let Err(e) = track.write_rtp(stamper.packetize(packet)).await {
                        break Err(write_error(&presence.closing, &e));
                    }
                }
                // What was thrown away shows as a jump in the timestamps
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break Ok(()),
            }
        };
        if let Some(line) = end_message("audio", &result)
            && !ending.begun()
        {
            println!("{line}");
        }
    });
}

/// Gives the sessions the packets that are ready.
#[cfg(feature = "audio")]
pub fn send_packets(
    encoder: &mut audio_capture::encoder::Encoder,
    now: Duration,
    packets: &broadcast::Sender<AudioPacket>,
) -> Result<(), String> {
    while let Some(packet) = encoder
        .poll(now)
        .map_err(|e| format!("Opus encoder: {e}"))?
    {
        // Fails while no session listens
        let _ = packets.send(AudioPacket {
            at: packet.at,
            position: packet.position,
            data: Bytes::from(packet.data),
        });
    }
    Ok(())
}

/// The test tone's frequencies, left and right: none is a harmonic of the other, so what leaks
/// from one channel to the other can be told apart.
#[cfg(feature = "audio")]
const TONE_HZ: [u32; audio_capture::hold::CHANNELS] = [440, 1000];
/// -20 dB: heard, not loud.
#[cfg(feature = "audio")]
const TONE_LEVEL: f64 = 0.1;

/// `count` samples of each channel of the test tone from sample `first` on, interleaved.
#[cfg(feature = "audio")]
fn tone(first: u64, count: u64) -> Vec<f32> {
    (first..first + count)
        .flat_map(|n| {
            // Whole numbers of cycles in a second: the phase never loses precision
            let second = (n % u64::from(CLOCK_RATE)) as f64 / f64::from(CLOCK_RATE);
            TONE_HZ.map(|hz| {
                (TONE_LEVEL * (std::f64::consts::TAU * f64::from(hz) * second).sin()) as f32
            })
        })
        .collect()
}

/// Starts a thread that encodes a test tone, a different one in each channel, by `clock`. Nothing
/// of this PC's sound is captured, and nothing plays on it.
#[cfg(feature = "audio")]
pub fn start_test_tone(clock: CaptureClock) -> Result<(AudioSource, SoundThreads), String> {
    use audio_capture::{encoder::Encoder, hold::Block};
    let (packets, _) = broadcast::channel(CHANNEL_CAPACITY);
    let source = AudioSource::new(packets.clone(), Arc::clone(&clock));
    let start = clock();
    let mut encoder = Encoder::new(start).map_err(|e| format!("Opus encoder: {e}"))?;
    let samples_in = |time: Duration| (time.as_nanos() * 48_000 / 1_000_000_000) as u64;
    let time_of = |samples: u64| Duration::from_nanos(samples * 1_000_000_000 / 48_000);
    let mut threads = SoundThreads::default();
    let stop = threads.stop_flag();
    let run = move || {
        let mut done = 0;
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            let now = clock();
            let count = samples_in(now.saturating_sub(start)).saturating_sub(done);
            let block = Block {
                at: start + time_of(done),
                samples: tone(done, count),
            };
            done += count;
            encoder.push(&block, now);
            if let Err(e) = send_packets(&mut encoder, now, &packets) {
                eprintln!("audio: stopped: {e}");
                return;
            }
        }
    };
    threads
        .spawn("test-tone", run)
        .map_err(|e| format!("test tone thread: {e}"))?;
    Ok((source, threads))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(at: Duration, position: u64) -> AudioPacket {
        AudioPacket {
            at,
            position,
            data: Bytes::from_static(&[0xfc]),
        }
    }

    #[test]
    fn test_each_packet_is_one_of_rtp_timed_by_its_position() {
        let clock = SharedAudioClock::default();
        let mut stamper = AudioStamper::new(9, 111, u16::MAX, u32::MAX - 959, Arc::clone(&clock));
        let first = stamper.packetize(packet(Duration::from_millis(500), 0));
        let second = stamper.packetize(packet(Duration::from_millis(520), 960));
        // A stall was skipped
        let third = stamper.packetize(packet(Duration::from_millis(600), 4800));
        let header = |p: &Packet| (p.header.sequence_number, p.header.timestamp);
        assert_eq!(header(&first), (u16::MAX, u32::MAX - 959));
        assert_eq!(header(&second), (0, 0), "both wrap");
        assert_eq!(header(&third), (1, 3840));
        assert_eq!((first.header.ssrc, first.header.payload_type), (9, 111));
        assert!(!first.header.marker);
        let clock = clock.lock().unwrap().expect("set");
        assert_eq!(clock.at(Duration::from_millis(610)), 3840 + 480);
        assert_eq!(
            clock.at(Duration::from_millis(500)),
            3840u32.wrapping_sub(4800)
        );
    }

    #[test]
    fn test_the_clock_follows_a_sound_card_off_ours() {
        // 300 ppm fast for an hour: a second off, if it were tied only once
        let clock = SharedAudioClock::default();
        let mut stamper = AudioStamper::new(9, 111, 0, 0, Arc::clone(&clock));
        for n in 0..180_000u64 {
            let at = Duration::from_secs_f64(n as f64 * 0.02 / (1.0 + 300e-6));
            stamper.packetize(packet(at, n * 960));
        }
        let hour = Duration::from_secs(3600);
        let captured = 3600.0 * 48_000.0 * (1.0 + 300e-6);
        let off = f64::from(clock.lock().unwrap().expect("set").at(hour)) - captured;
        assert!(off.abs() < 48.0, "{off} samples: over 1 ms");
    }

    /// The level of `hz` in one channel of interleaved `samples` (a whole number of its cycles).
    #[cfg(feature = "audio")]
    fn level(samples: &[f32], channel: usize, hz: u32) -> f64 {
        let (mut re, mut im, mut count) = (0.0, 0.0, 0.0);
        for (n, sample) in samples.iter().skip(channel).step_by(2).enumerate() {
            let phase = std::f64::consts::TAU * f64::from(hz) * n as f64 / 48_000.0;
            re += f64::from(*sample) * phase.cos();
            im += f64::from(*sample) * phase.sin();
            count += 1.0;
        }
        2.0 * re.hypot(im) / count
    }

    #[cfg(feature = "audio")]
    #[test]
    fn test_the_tone_has_another_frequency_in_each_channel() {
        let samples = tone(47_000, 48_000);
        for (channel, hz) in TONE_HZ.into_iter().enumerate() {
            assert!((level(&samples, channel, hz) - TONE_LEVEL).abs() < 1e-3);
            assert!(level(&samples, 1 - channel, hz) < 1e-6);
        }
    }

    #[tokio::test]
    async fn test_the_threads_end_when_told_or_dropped_and_one_that_hangs_is_told() {
        let running = |threads: &mut SoundThreads| {
            let (stop, alive) = (threads.stop_flag(), Arc::new(()));
            let here = Arc::downgrade(&alive);
            let run = move || {
                let _alive = alive;
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            threads.spawn("test", run).unwrap();
            here
        };
        let mut threads = SoundThreads::default();
        let first = running(&mut threads);
        // One that broke does not keep the other
        threads
            .spawn("test", || panic!("expected in this test"))
            .unwrap();
        assert_eq!(threads.stop().await, Ok(()));
        assert_eq!(first.strong_count(), 0);

        let mut dropped = SoundThreads::default();
        let second = running(&mut dropped);
        drop(dropped);
        while second.strong_count() > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        let mut hangs = SoundThreads::default();
        let (_release, released) = std::sync::mpsc::channel::<()>();
        hangs
            .spawn("test", move || {
                let _ = released.recv();
            })
            .unwrap();
        tokio::time::pause();
        let problem = hangs.stop().await.unwrap_err();
        assert!(problem.contains("did not stop in time"), "{problem}");
    }

    #[cfg(feature = "audio")]
    #[tokio::test]
    async fn test_the_tone_comes_as_a_packet_every_20_ms_soon_after_its_time() {
        let clock = crate::video::clock_since(std::time::Instant::now());
        let (source, _threads) = start_test_tone(Arc::clone(&clock)).expect("tone");
        let mut packets = source.subscribe();
        let mut last: Option<AudioPacket> = None;
        for _ in 0..50 {
            let packet = tokio::time::timeout(Duration::from_secs(2), packets.recv())
                .await
                .expect("in time")
                .expect("not behind");
            // The frame, the limiter and the codec; room for a busy machine
            let age = clock().saturating_sub(packet.at);
            assert!(age < Duration::from_millis(200), "{age:?}");
            // Stereo, 20 ms, full band (RFC 6716 3.1)
            assert_eq!(packet.data[0], 31 << 3 | 1 << 2);
            if let Some(last) = last {
                assert_eq!(packet.position, last.position + 960);
            }
            last = Some(packet);
        }
    }
}
