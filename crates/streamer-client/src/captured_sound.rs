//! The sound of `--source screen --audio`: what the programs on this PC play, less those the rules
//! of `audio_capture::rules` keep out, and the terminal's list of both.
//!
//! The video never depends on it: whatever fails here is told, and the sound goes silent.

use crate::{
    audio::{self, AudioSource, CHANNEL_CAPACITY},
    video::CaptureClock,
};
use audio_capture::{
    capture::{self, Event},
    encoder::Encoder,
    graph::Program,
    rules::Allowed,
};
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::AtomicBool,
        mpsc::{self, RecvTimeoutError},
    },
    time::Duration,
};
use tokio::sync::broadcast;

/// Silence is sent too, so the encoder is asked for packets with or without news.
const POLL: Duration = Duration::from_millis(10);
/// Never set: the capture lasts as long as the process, and PipeWire removes its node and links
/// with it.
static STOP: AtomicBool = AtomicBool::new(false);

/// Starts capturing, for the life of the process. `clock` must be CLOCK_MONOTONIC, the blocks'.
pub fn start(allowed: Allowed, clock: CaptureClock) -> Result<AudioSource, String> {
    let (packets, _) = broadcast::channel(CHANNEL_CAPACITY);
    let source = AudioSource::new(packets.clone(), Arc::clone(&clock));
    let mut encoder = Encoder::new(clock()).map_err(|e| format!("Opus encoder: {e}"))?;
    let options = capture::Options {
        allowed,
        list_only: false,
    };
    let (sender, events) = mpsc::channel();
    // Not on PipeWire's thread: the encoding, nor a terminal that takes its time
    let encode = move || {
        let mut terminal = Terminal::default();
        let mut gone = false;
        loop {
            match events.recv_timeout(POLL) {
                Ok(Event::Block(block)) => encoder.push(&block, clock()),
                Ok(event) => terminal.tell(&event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if !gone {
                        eprintln!("audio: the capture broke: the video goes on, without sound");
                        gone = true;
                    }
                    std::thread::sleep(POLL);
                }
            }
            if let Err(e) = audio::send_packets(&mut encoder, clock(), &packets) {
                eprintln!("audio: stopped: {e}: the video goes on, without sound");
                return;
            }
        }
    };
    let thread = |name: &str| std::thread::Builder::new().name(name.to_owned());
    thread("sound-encoder")
        .spawn(encode)
        .map_err(|e| format!("encoder thread: {e}"))?;
    thread("sound-capture")
        .spawn(move || {
            capture::run(&options, &STOP, move |event| {
                let _ = sender.send(event);
            });
        })
        .map_err(|e| format!("capture thread: {e}"))?;
    Ok(source)
}

/// What the terminal was told, not to say it again: a PipeWire that is gone is tried every second.
#[derive(Default)]
struct Terminal {
    failed: bool,
}

impl Terminal {
    fn tell(&mut self, event: &Event) {
        let Some(text) = self.text(event) else {
            return;
        };
        match event {
            Event::Disconnected(_) => eprintln!("{text}"),
            _ => println!("{text}"),
        }
    }

    fn text(&mut self, event: &Event) -> Option<String> {
        match event {
            Event::Connected => std::mem::take(&mut self.failed)
                .then(|| "audio: capturing again".to_owned()),
            Event::Disconnected(reason) => (!std::mem::replace(&mut self.failed, true)).then(|| {
                format!(
                    "audio: no capture ({reason}): the video goes on, without sound; trying again \
                     every second"
                )
            }),
            Event::Programs(programs) => Some(list(programs)),
            Event::Block(_) => None,
        }
    }
}

/// The programs playing, one per line.
fn list(programs: &BTreeSet<Program>) -> String {
    if programs.is_empty() {
        return "audio: no program is playing".to_owned();
    }
    let mut text = "audio: programs playing now:".to_owned();
    for program in programs {
        text += &match &program.excluded {
            None => format!("\n    captured  {}", program.name),
            Some(reason) => format!("\n    excluded  {} ({reason})", program.name),
        };
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_list_says_who_is_captured_and_why_the_others_are_not() {
        let program = |name: &str, excluded: Option<&str>| Program {
            name: name.to_owned(),
            excluded: excluded.map(str::to_owned),
        };
        let programs = BTreeSet::from([
            program("vesktop", Some("Discord")),
            program("mpv", None),
            program("Firefox", Some("browser, not allowed")),
        ]);
        let text = Terminal::default().text(&Event::Programs(programs));
        assert_eq!(
            text.as_deref(),
            Some(
                "audio: programs playing now:\n    excluded  Firefox (browser, not allowed)\n    \
                 captured  mpv\n    excluded  vesktop (Discord)"
            )
        );
        let none = Terminal::default().text(&Event::Programs(BTreeSet::new()));
        assert_eq!(none.as_deref(), Some("audio: no program is playing"));
    }

    #[test]
    fn test_a_failure_is_told_once_until_the_capture_is_back() {
        let mut terminal = Terminal::default();
        let gone = Event::Disconnected("no PipeWire".to_owned());
        assert_eq!(terminal.text(&Event::Connected), None, "nothing failed yet");
        let told = terminal.text(&gone).expect("told");
        assert!(told.contains("(no PipeWire): the video goes on"), "{told}");
        assert_eq!(terminal.text(&gone), None);
        assert_eq!(
            terminal.text(&Event::Connected).as_deref(),
            Some("audio: capturing again")
        );
        assert!(terminal.text(&gone).is_some());
    }

    /// Against a PipeWire of a container, never this PC's: only with SOUND_TEST_SECONDS set and
    /// where docker says it is one. Writes the packets, each after its length (2 bytes), capture
    /// time and age (8 bytes each, ns), to SOUND_TEST_OUT.
    #[test]
    #[ignore = "captures: only in a container"]
    fn test_captures_in_a_container() {
        assert!(std::path::Path::new("/.dockerenv").exists(), "no container");
        let seconds = std::env::var("SOUND_TEST_SECONDS")
            .unwrap()
            .parse()
            .unwrap();
        let clock: CaptureClock = Arc::new(screen_capture::thread::monotonic_now);
        let source = start(Allowed::default(), Arc::clone(&clock)).unwrap();
        let mut packets = source.subscribe();
        let mut out = Vec::new();
        let end = clock() + Duration::from_secs(seconds);
        while clock() < end {
            let packet = packets.blocking_recv().expect("the sound goes on");
            let age = clock().saturating_sub(packet.at);
            out.extend((packet.data.len() as u16).to_le_bytes());
            out.extend((packet.at.as_nanos() as u64).to_le_bytes());
            out.extend((age.as_nanos() as u64).to_le_bytes());
            out.extend_from_slice(&packet.data);
        }
        std::fs::write(std::env::var("SOUND_TEST_OUT").unwrap(), out).unwrap();
    }
}
