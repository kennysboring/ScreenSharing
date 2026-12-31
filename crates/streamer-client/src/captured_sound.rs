//! The sound of `--source screen --audio`: what the programs on this PC play, less those the rules
//! of `audio_capture::rules` keep out and those turned off, and the list of all of them for the
//! terminal and the panel, where they are switched.
//!
//! The video never depends on it: whatever fails here is told, and the sound goes silent.

use crate::{
    audio::{self, AudioSource, CHANNEL_CAPACITY, SoundThreads},
    panel::{ProgramView, Sound, SoundFailure, SoundView, StoreProblem, Switch, SwitchError},
    sound_choices::Store,
    video::CaptureClock,
};
use audio_capture::{
    capture::{self, Event},
    choices::{Change, Choices, Shared, can_be_saved},
    encoder::Encoder,
    graph::Program,
    rules::Reason,
};
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::Ordering,
        mpsc::{self, RecvTimeoutError},
    },
    time::Duration,
};
use tokio::sync::broadcast;

/// Silence is sent too, so the encoder is asked for packets with or without news.
const POLL: Duration = Duration::from_millis(10);

const ON_MICROPHONE: &str = "it uses the microphone: if it has a voice chat, the voices of the \
                             others in it go into the stream too";
const ECHO: &str = "if the stream's page is open in it with the sound on, there will be an echo";
const THIS_TIME: &str = "it cannot be told from other programs: turned on, it is only until it \
                         closes";

/// The programs playing and what was chosen of them, between the capture and the panel.
pub struct Control {
    choices: Shared,
    /// Where what is chosen is kept, if there is a place
    store: Option<Store>,
    /// Held from a switch until it is stored, so that the last one is what stays
    switching: Mutex<()>,
    now: Mutex<Now>,
}

#[derive(Default)]
struct Now {
    programs: BTreeSet<Program>,
    /// Why there is no sound at all
    failure: Option<SoundFailure>,
    /// What went wrong with the stored choices
    store_problem: Option<StoreProblem>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Control {
    /// From the options and what is stored. A file that is not valid is told, and left as it is
    /// until something is switched.
    pub fn new(mut choices: Choices, store: Result<Store, String>) -> Arc<Self> {
        let mut now = Now::default();
        let store = store
            .inspect_err(|e| {
                now.store_problem = Some(StoreProblem {
                    unread: false,
                    detail: format!("what you choose is not kept: {e}"),
                });
            })
            .ok();
        if let Some(store) = &store {
            match store.load() {
                Ok(saved) => choices.store(saved),
                Err(e) => {
                    now.store_problem = Some(StoreProblem {
                        unread: true,
                        detail: format!(
                            "the choices in {} were not read ({e}): the defaults are used, and \
                             the next change replaces that file",
                            store.path().display()
                        ),
                    });
                }
            }
        }
        if let Some(problem) = &now.store_problem {
            eprintln!("audio: {}", problem.detail);
        }
        Arc::new(Self {
            choices: Shared::new(choices),
            store,
            switching: Mutex::default(),
            now: Mutex::new(now),
        })
    }

    fn fail(&self, reason: &str) {
        lock(&self.now).failure = Some(SoundFailure {
            retrying: false,
            detail: reason.to_owned(),
        });
    }

    /// The capture was stopped: nothing is known of the programs any more, and nothing is wrong.
    fn stopped(&self) {
        let mut now = lock(&self.now);
        now.programs.clear();
        now.failure = None;
    }

    fn see(&self, event: &Event) {
        let mut now = lock(&self.now);
        match event {
            Event::Connected => now.failure = None,
            Event::Disconnected(reason) => {
                now.failure = Some(SoundFailure {
                    retrying: true,
                    detail: format!("no capture ({reason})"),
                });
                now.programs.clear();
            }
            Event::Programs(programs) => now.programs.clone_from(programs),
            Event::Block(_) => {}
        }
    }
}

impl Sound for Control {
    fn view(&self) -> SoundView {
        let now = lock(&self.now);
        SoundView {
            failure: now.failure.clone(),
            silent: silent(&now.programs).is_some(),
            store_problem: now.store_problem.clone(),
            programs: now.programs.iter().map(view).collect(),
        }
    }

    fn switch(&self, id: &str, switch: Switch) -> Result<(), SwitchError> {
        let _switching = lock(&self.switching);
        let programs = lock(&self.now).programs.clone();
        let mut found = programs
            .iter()
            .filter(|program| program.id == id)
            .peekable();
        if found.peek().is_none() {
            return Err(SwitchError::NotPlaying);
        }
        let change = match switch {
            Switch::Sound(on) => Change::Sound(on),
            Switch::InCall(on) => Change::InCall(on),
        };
        let allowed = |program: &Program| {
            can_switch(program) && (program.browser || matches!(change, Change::Sound(_)))
        };
        if !found.any(allowed) {
            return Err(SwitchError::Never);
        }
        if let Some(saved) = self.choices.set(id, change)
            && let Some(store) = &self.store
        {
            let problem = store.save(&saved).err().map(|e| {
                let detail = format!("the change was not kept for the next time: {e}");
                eprintln!("audio: {detail}");
                StoreProblem {
                    unread: false,
                    detail,
                }
            });
            lock(&self.now).store_problem = problem;
        }
        Ok(())
    }
}

fn can_switch(program: &Program) -> bool {
    !program.excluded.is_some_and(Reason::is_final)
}

fn view(program: &Program) -> ProgramView {
    ProgramView {
        id: program.id.clone(),
        name: program.name.clone(),
        captured: program.excluded.is_none(),
        // Out only for as long as the call
        on: matches!(program.excluded, None | Some(Reason::InCall)),
        reason: program.excluded.map(code),
        can_switch: can_switch(program),
        in_call: (program.browser && can_switch(program)).then_some(program.in_call),
        notes: notes(program)
            .into_iter()
            .map(|note| match note {
                ECHO => "echo",
                ON_MICROPHONE => "microphone",
                _ => "thisTime",
            })
            .collect(),
    }
}

/// The page's name for it: the words there are its own.
fn code(reason: Reason) -> &'static str {
    match reason {
        Reason::Discord => "discord",
        Reason::Mixer => "mixer",
        Reason::RecordsSound => "recordsSound",
        Reason::Pending => "pending",
        Reason::Unknown => "unknown",
        Reason::CallApp => "callApp",
        Reason::InCall => "inCall",
        Reason::Option => "option",
        Reason::TurnedOff => "turnedOff",
    }
}

/// What to know of a program that is in, or that could be.
fn notes(program: &Program) -> Vec<&'static str> {
    let captured = program.excluded.is_none();
    [
        (captured && program.browser, ECHO),
        (captured && program.microphone, ON_MICROPHONE),
        (can_switch(program) && !can_be_saved(&program.id), THIS_TIME),
    ]
    .into_iter()
    .filter_map(|(applies, note)| applies.then_some(note))
    .collect()
}

/// Why the stream has no sound though something plays, if that is so.
fn silent(programs: &BTreeSet<Program>) -> Option<String> {
    let mut out = Vec::new();
    for program in programs {
        out.push(format!("{} ({})", program.name, program.excluded?));
    }
    (!out.is_empty()).then(|| {
        format!(
            "the stream has no sound: every program playing is left out: {}",
            out.join("; ")
        )
    })
}

/// Starts capturing, until the threads are stopped. `clock` must be CLOCK_MONOTONIC, the blocks'.
/// `panel_url` is for the terminal.
pub fn start(
    control: &Arc<Control>,
    clock: CaptureClock,
    panel_url: String,
) -> Result<(AudioSource, SoundThreads), String> {
    try_start(control, clock, panel_url).inspect_err(|e| control.fail(e))
}

fn try_start(
    control: &Arc<Control>,
    clock: CaptureClock,
    panel_url: String,
) -> Result<(AudioSource, SoundThreads), String> {
    let (packets, _) = broadcast::channel(CHANNEL_CAPACITY);
    let source = AudioSource::new(packets.clone(), Arc::clone(&clock));
    let mut encoder = Encoder::new(clock()).map_err(|e| format!("Opus encoder: {e}"))?;
    let options = capture::Options {
        choices: control.choices.clone(),
        list_only: false,
    };
    let control = Arc::clone(control);
    let (sender, events) = mpsc::channel();
    let mut threads = SoundThreads::default();
    let stop = threads.stop_flag();
    // Not on PipeWire's thread: the encoding, nor a terminal that takes its time
    let encode = move || {
        let mut terminal = Terminal {
            failed: false,
            panel_url,
        };
        let mut gone = false;
        loop {
            let event = events.recv_timeout(POLL);
            // After the wait: the capture that was stopped may be gone already
            if stop.load(Ordering::Relaxed) {
                control.stopped();
                return;
            }
            match event {
                Ok(Event::Block(block)) => encoder.push(&block, clock()),
                Ok(event) => {
                    control.see(&event);
                    terminal.tell(&event);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if !gone {
                        eprintln!("audio: the capture broke: the video goes on, without sound");
                        control.fail("the capture broke");
                        gone = true;
                    }
                    std::thread::sleep(POLL);
                }
            }
            if let Err(e) = audio::send_packets(&mut encoder, clock(), &packets) {
                eprintln!("audio: stopped: {e}: the video goes on, without sound");
                control.fail(&format!("stopped: {e}"));
                return;
            }
        }
    };
    threads
        .spawn("sound-encoder", encode)
        .map_err(|e| format!("encoder thread: {e}"))?;
    let stop = threads.stop_flag();
    threads
        .spawn("sound-capture", move || {
            capture::run(&options, &stop, move |event| {
                let _ = sender.send(event);
            });
        })
        .map_err(|e| format!("capture thread: {e}"))?;
    Ok((source, threads))
}

/// What the terminal was told, not to say it again: a PipeWire that is gone is tried every second.
struct Terminal {
    failed: bool,
    panel_url: String,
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
            Event::Programs(programs) => Some(list(programs, &self.panel_url)),
            Event::Block(_) => None,
        }
    }
}

/// The programs playing, one per line, and what to know of them.
fn list(programs: &BTreeSet<Program>, panel_url: &str) -> String {
    if programs.is_empty() {
        return "audio: no program is playing".to_owned();
    }
    let mut text = "audio: programs playing now:".to_owned();
    for program in programs {
        text += &match program.excluded {
            None => format!("\n    captured  {}", program.name),
            Some(reason) => format!("\n    excluded  {} ({reason})", program.name),
        };
        for note in notes(program) {
            text += &format!("\n              {note}");
        }
    }
    if let Some(silent) = silent(programs) {
        text += &format!("\naudio: WARNING: {silent}");
    }
    if programs.iter().any(can_switch) {
        text += &format!("\naudio: turn programs on and off at {panel_url}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound_choices::tests::Folder;

    fn program(name: &str, excluded: Option<Reason>) -> Program {
        Program {
            name: name.to_owned(),
            id: name.to_lowercase(),
            excluded,
            browser: name == "Firefox",
            microphone: false,
            in_call: false,
        }
    }

    fn control(folder: &Folder, programs: &[Program]) -> Arc<Control> {
        let control = Control::new(Choices::default(), Ok(folder.store()));
        control.see(&Event::Programs(programs.iter().cloned().collect()));
        control
    }

    fn terminal() -> Terminal {
        Terminal {
            failed: false,
            panel_url: "http://127.0.0.1:8787".to_owned(),
        }
    }

    #[test]
    fn test_the_list_says_who_is_captured_and_why_the_others_are_not() {
        let programs = BTreeSet::from([
            program("vesktop", Some(Reason::Discord)),
            Program {
                microphone: true,
                ..program("game", None)
            },
            program("Firefox", None),
            program("mpv", Some(Reason::TurnedOff)),
        ]);
        let text = terminal().text(&Event::Programs(programs));
        assert_eq!(
            text,
            Some(format!(
                "audio: programs playing now:\n    captured  Firefox\n              {ECHO}\n    \
                 captured  game\n              {ON_MICROPHONE}\n    excluded  mpv (turned off)\n    \
                 excluded  vesktop (Discord, never captured)\n\
                 audio: turn programs on and off at http://127.0.0.1:8787"
            ))
        );
        let none = terminal().text(&Event::Programs(BTreeSet::new()));
        assert_eq!(none.as_deref(), Some("audio: no program is playing"));
    }

    #[test]
    fn test_a_stream_without_sound_says_why_everywhere() {
        let folder = Folder::new();
        let game = program("game", Some(Reason::TurnedOff));
        let discord = program("vesktop", Some(Reason::Discord));
        let why = "the stream has no sound: every program playing is left out: game (turned off); \
                   vesktop (Discord, never captured)";
        let programs = [game, discord.clone()];
        assert!(control(&folder, &programs).view().silent);
        assert_eq!(silent(&programs.clone().into()).as_deref(), Some(why));
        assert!(list(&programs.into(), "").contains(&format!("WARNING: {why}")));
        // Nothing playing, or something in: there is nothing to explain
        for programs in [vec![], vec![discord, program("mpv", None)]] {
            assert!(!control(&folder, &programs).view().silent);
        }
    }

    #[test]
    fn test_a_switch_reaches_the_capture_and_the_next_run() {
        let folder = Folder::new();
        let firefox = Program {
            excluded: Some(Reason::InCall),
            ..program("Firefox", None)
        };
        let control = control(&folder, &[firefox, program("mpv", None)]);
        let before = control.choices.version();
        assert_eq!(control.switch("mpv", Switch::Sound(false)), Ok(()));
        assert_eq!(control.switch("firefox", Switch::InCall(true)), Ok(()));
        assert_ne!(control.choices.version(), before);
        let saved = folder.store().load().unwrap();
        assert_eq!(saved["mpv"].sound, Some(false));
        assert_eq!(saved["firefox"].in_call, Some(true));
        assert_eq!(&saved, control.choices.get().saved());
        let next = Control::new(Choices::default(), Ok(folder.store()));
        assert_eq!(next.choices.get().saved(), &saved);
    }

    #[test]
    fn test_what_the_panel_cannot_switch() {
        let folder = Folder::new();
        let control = control(
            &folder,
            &[
                program("vesktop", Some(Reason::Discord)),
                program("effects", Some(Reason::Mixer)),
                program("obs", Some(Reason::RecordsSound)),
                program("new", Some(Reason::Pending)),
                program("mpv", None),
            ],
        );
        for never in ["vesktop", "effects", "obs", "new"] {
            let refused = control.switch(never, Switch::Sound(true));
            assert_eq!(refused, Err(SwitchError::Never), "{never}");
        }
        let not_a_browser = control.switch("mpv", Switch::InCall(true));
        assert_eq!(not_a_browser, Err(SwitchError::Never));
        let gone = control.switch("other", Switch::Sound(true));
        assert_eq!(gone, Err(SwitchError::NotPlaying));
        assert_eq!(control.choices.version(), 0);
        assert!(!folder.store().path().exists());
    }

    #[test]
    fn test_a_file_that_is_not_valid_gives_the_defaults_and_is_told() {
        let folder = Folder::new();
        folder.store().save(&Default::default()).unwrap();
        std::fs::write(folder.store().path(), "{").unwrap();
        let control = control(&folder, &[program("mpv", None)]);
        assert!(control.choices.get().saved().is_empty());
        let problem = control.view().store_problem.expect("told");
        assert!(problem.unread);
        assert!(problem.detail.contains("the defaults are used"));
        assert_eq!(std::fs::read(folder.store().path()).unwrap(), b"{");
        control.switch("mpv", Switch::Sound(false)).unwrap();
        assert_eq!(control.view().store_problem, None);
        assert_eq!(folder.store().load().unwrap().len(), 1);
    }

    #[test]
    fn test_a_choice_that_cannot_be_kept_still_counts_now() {
        let folder = Folder::new();
        // A file where the folder should be
        std::fs::write(folder.0.join("config"), "").unwrap();
        let control = control(&folder, &[program("mpv", None)]);
        assert_eq!(control.switch("mpv", Switch::Sound(false)), Ok(()));
        assert_eq!(control.choices.get().saved()["mpv"].sound, Some(false));
        let problem = control.view().store_problem.expect("told");
        assert!(!problem.unread && problem.detail.contains("not kept"));
    }

    #[test]
    fn test_the_panel_is_told_when_the_capture_fails_and_is_back() {
        let folder = Folder::new();
        let control = control(&folder, &[program("mpv", None)]);
        control.see(&Event::Disconnected("no PipeWire".to_owned()));
        let view = control.view();
        let failure = view.failure.unwrap();
        assert!(failure.retrying && failure.detail.contains("no PipeWire"));
        assert!(view.programs.is_empty(), "not known any more");
        control.see(&Event::Connected);
        assert_eq!(control.view().failure, None);
    }

    #[test]
    fn test_a_failure_is_told_once_until_the_capture_is_back() {
        let mut terminal = terminal();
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

    /// The panel at its address with made-up programs, for a look at it: the real rules, choices
    /// and page, no PipeWire. For PANEL_DEMO_SECONDS.
    #[tokio::test]
    #[ignore = "serves the panel to look at it"]
    async fn test_serves_the_panel() {
        use crate::panel::{Panel, Phase, listen, run_panel};
        use audio_capture::graph::{Graph, Properties};
        let seconds = std::env::var("PANEL_DEMO_SECONDS").expect("for how long");
        let folder = Folder::new();
        let control = Control::new(Choices::default(), Ok(folder.store()));
        let mut graph = Graph::default();
        let recording = "Stream/Input/Audio";
        let playback = "Stream/Output/Audio";
        for (id, (name, binary, class)) in [
            ("deadlock.exe", "wine64-preloader", playback),
            ("deadlock.exe", "wine64-preloader", recording),
            ("Firefox", "firefox", playback),
            ("Brave", "brave", playback),
            ("Brave", "brave", recording),
            ("vesktop", "vesktop", playback),
            ("Telegram Desktop", "telegram-desktop", playback),
            ("Chromium", "steamwebhelper", playback),
            ("<img src=x onerror=alert(1)>", "game", playback),
        ]
        .into_iter()
        .enumerate()
        {
            let client = 2 * id as u32;
            let of = |pairs: &[(&'static str, &str)]| -> Properties {
                pairs.iter().map(|&(k, v)| (k, v.to_owned())).collect()
            };
            graph.add_client(client);
            let who = [
                ("application.name", name),
                ("application.process.binary", binary),
            ];
            graph.client_info(client, of(&who));
            graph.add_node(client + 1);
            let stream = [("media.class", class), ("client.id", &client.to_string())];
            graph.node_info(client + 1, of(&stream));
        }
        let panel = Panel::new(Phase::Live {
            viewer_link: "https://stream.example/room/example".to_owned(),
            since: std::time::Instant::now(),
        });
        let sound: crate::panel::PanelSound = Some(control.clone());
        let (listener, port) = listen().await.unwrap();
        tokio::spawn(run_panel(
            listener,
            port,
            Arc::new(Mutex::new(panel)),
            sound,
            None,
            crate::panel::Pages::new(),
        ));
        let end = tokio::time::Instant::now() + Duration::from_secs(seconds.parse().unwrap());
        while tokio::time::Instant::now() < end {
            let programs = graph.plan(&control.choices.get()).programs;
            control.see(&Event::Programs(programs));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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
        let control = Control::new(Choices::default(), Err("a test".to_owned()));
        let (source, _threads) = start(&control, Arc::clone(&clock), String::new()).unwrap();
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

    /// Starts and stops 20 times while a program named "mpv" plays: each time its sound comes, and
    /// nothing is left after. As above, against a container's PipeWire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "captures: only in a container"]
    async fn test_20_captures_leave_nothing_in_a_container() {
        assert!(std::path::Path::new("/.dockerenv").exists(), "no container");
        let open = || {
            let count = |dir| std::fs::read_dir(dir).unwrap().count();
            (count("/proc/self/task"), count("/proc/self/fd"))
        };
        let memory = || {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
            line.split_whitespace().nth(1).unwrap().to_owned()
        };
        // The capture's node, as the rest of the PC sees it
        let node = || {
            let dump = std::process::Command::new("pw-dump").output();
            String::from_utf8(dump.unwrap().stdout)
                .unwrap()
                .contains("\"screensharing-audio\"")
        };
        let clock: CaptureClock = Arc::new(screen_capture::thread::monotonic_now);
        // One for all, as the panel's
        let control = Control::new(Choices::default(), Err("a test".to_owned()));
        let mut before = None;
        for cycle in 0..25 {
            if cycle == 5 {
                before = Some((open(), memory()));
            }
            let (source, threads) = start(&control, Arc::clone(&clock), String::new()).unwrap();
            let mut packets = source.subscribe();
            // Silence is a few bytes, but for the encoder's first packets
            let heard = async {
                let mut loud = 0;
                while loud < 10 {
                    let packet = packets.recv().await.unwrap();
                    let captured = control.view().programs.iter().any(|p| p.captured);
                    let is_loud = captured && packet.data.len() >= 40;
                    loud = if is_loud { loud + 1 } else { 0 };
                }
            };
            tokio::time::timeout(Duration::from_secs(5), heard)
                .await
                .expect("the program's sound");
            assert!(node(), "{cycle}: the node is there");
            let start = std::time::Instant::now();
            assert_eq!(threads.stop().await, Ok(()));
            assert!(start.elapsed() < Duration::from_secs(1), "{cycle}");
            assert!(!node(), "{cycle}: the node is gone");
            assert!(control.view().programs.is_empty());
            assert!(control.view().failure.is_none());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (before, after) = (before.unwrap(), (open(), memory()));
        println!("usage before {before:?}, after {after:?} (threads, files), kB");
        assert_eq!(before.0, after.0);
    }
}
