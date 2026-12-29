//! Which programs' sound goes into the stream.
//!
//! The person streaming is in a Discord call with the viewers: if Discord's sound were captured,
//! they would hear their own voices back, late. So some programs never go in, whatever anyone
//! chooses ([`Reason::is_final`]):
//! 1. a known Discord client, by any of its names;
//! 2. a program that plays other programs' sound (a loopback, an equalizer), or that records it
//!    (what an output plays, another program's stream): Discord's could be in it;
//! 3. one that has not said yet who it is.
//!
//! Every other program goes in unless turned off, except three kinds that are out until turned on:
//! 4. one that cannot be told apart from others: no name or binary, or only generic ones
//!    (Electron's, Chromium's in something that is not a browser). It could be a Discord client
//!    that is not on the list, so turning it on is for that very process, and never stored;
//! 5. a known app for calls;
//! 6. a browser while it uses the microphone: the call may be Discord's, in a tab. Keeping it is a
//!    choice of its own, apart from the one to have the browser in at all.
//!
//! What was chosen is in [`Choices`]. Pure functions over what the audio server says of each
//! stream: no PipeWire here.

use crate::choices::Choices;
use std::fmt;

/// What a stream says about the program it belongs to: its own properties, or its client's where
/// it has none. All of it is the program's word.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    /// `application.name`
    pub name: Option<String>,
    /// `application.process.binary`
    pub binary: Option<String>,
    /// `application.id`
    pub app_id: Option<String>,
    /// `pipewire.access.portal.app_id`: a sandboxed program's
    pub portal_app_id: Option<String>,
    /// `node.name`
    pub node_name: Option<String>,
    /// `application.process.id`: inside a sandbox, not the real one
    pub pid: Option<u32>,
}

/// A stream that plays sound.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Playback {
    pub identity: Identity,
    /// Whether it has a `node.link-group`: the output half of a loopback or a filter
    pub in_link_group: bool,
}

/// Why a program is not captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    Discord,
    Mixer,
    RecordsSound,
    Pending,
    Unknown,
    CallApp,
    InCall,
    /// `--audio-exclude`
    Option,
    TurnedOff,
}

impl Reason {
    /// No choice lets the program in.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::Discord | Self::Mixer | Self::RecordsSound | Self::Pending
        )
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Discord => "Discord, never captured",
            Self::Mixer => "plays other programs' sound, never captured",
            Self::RecordsSound => "records other programs' sound, never captured",
            Self::Pending => "not identified yet",
            Self::Unknown => "unknown program",
            Self::CallApp => "app for calls",
            Self::InCall => "browser using the microphone",
            Self::Option => "--audio-exclude",
            Self::TurnedOff => "turned off",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Capture,
    Exclude(Reason),
}

/// Parts of the names of Discord and its clients, compared inside [`folded`] names: "discord"
/// also finds `DiscordCanary`, `com.discordapp.Discord` and `discord_capture`.
const DISCORD: &[&str] = &[
    "discord", "vesktop", "vencord", "equibop", "equicord", "legcord", "armcord", "webcord",
    "goofcord", "dorion", "abaddon", "dissent",
];

/// Browsers, as whole [`words`] of a name: "opera" is not in "operator".
const BROWSERS: &[&str] = &[
    "firefox",
    "librewolf",
    "waterfox",
    "floorp",
    "zen",
    "chrome",
    "chromium",
    "brave",
    "msedge",
    "edge",
    "opera",
    "vivaldi",
    "thorium",
    "epiphany",
    "falkon",
    "konqueror",
    "qutebrowser",
];

/// Binaries that say nothing of the program running in them, as [`folded`] names (Electron's may
/// end in its version: `electron37`).
const GENERIC_BINARIES: &[&str] = &["electron", "nw", "webkitwebprocess", "qtwebengineprocess"];

/// Binaries that play what other programs play, as [`folded`] names. Only binaries: PipeWire's ALSA
/// plugin calls every program "PipeWire ALSA [...]".
const MIXERS: &[&str] = &[
    "easyeffects",
    "pulseeffects",
    "jamesdsp",
    "pipewire",
    "pipewirepulse",
    "pulseaudio",
    "wireplumber",
    "pwloopback",
];

/// Wine's loaders, Proton's too, as [`folded`] names: the binary of every program run in it. What
/// tells one from the other is the name, the `.exe`'s.
const WINE_LOADERS: &[&str] = &["wine", "wine64", "winepreloader", "wine64preloader"];

/// Apps for calls, as whole [`words`] of a name or a binary, without the version at their end.
/// The last line's hold other services, Discord's too if it was added to them.
const CALL_APPS: &[&str] = &[
    "zoom",
    "zoomus",
    "teams",
    "skype",
    "skypeforlinux",
    "slack",
    "telegram",
    "whatsapp",
    "whatsdesk",
    "whatsie",
    "wasistlos",
    "zapzap",
    "viber",
    "mumble",
    "teamspeak",
    "ts3client",
    "webex",
    "ciscocollabhost",
    "jitsi",
    "jami",
    "linphone",
    "zoiper",
    "twinkle",
    "guilded",
    "revolt",
    "stoat",
    "nheko",
    "fluffychat",
    "mattermost",
    "rocketchat",
    "ferdium",
    "ferdi",
    "franz",
    "rambox",
    "hamsket",
];

/// More of them, whose names are also ordinary words: only as a whole [`folded`] name.
const CALL_APPS_WHOLE: &[&str] = &[
    "signal",
    "signaldesktop",
    "orgsignalsignal",
    "element",
    "elementdesktop",
    "imriotriot",
    "wire",
    "wiredesktop",
    "comwirewiredesktop",
    "session",
    "sessiondesktop",
    "gnomecalls",
];

/// Binaries that run many programs: which one is in the name.
const INTERPRETERS: &[&str] = &[
    "python", "java", "javaw", "node", "mono", "dotnet", "ruby", "perl",
];

/// Lower case, letters and digits only.
pub(crate) fn folded(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// `name` folded, or `None` if nothing is left of it.
fn known(name: &Option<String>) -> Option<String> {
    name.as_deref().map(folded).filter(|name| !name.is_empty())
}

/// The words of a name: `com.brave.Browser` is com, brave, browser.
fn words(name: &str) -> impl Iterator<Item = String> {
    name.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(folded)
}

fn has_browser_word(name: &Option<String>) -> bool {
    name.as_deref()
        .is_some_and(|name| words(name).any(|word| BROWSERS.contains(&word.as_str())))
}

pub(crate) fn is_discord_name(name: &str) -> bool {
    let name = folded(name);
    DISCORD.iter().any(|part| name.contains(part))
}

/// "electron", "electron37"
fn without_version(name: &str) -> &str {
    name.trim_end_matches(|c: char| c.is_ascii_digit())
}

impl Identity {
    fn texts(&self) -> [&Option<String>; 5] {
        [
            &self.name,
            &self.binary,
            &self.app_id,
            &self.portal_app_id,
            &self.node_name,
        ]
    }

    /// A known Discord client, by any of its names: one is enough.
    fn is_discord(&self) -> bool {
        self.texts()
            .into_iter()
            .flatten()
            .any(|name| is_discord_name(name))
    }

    /// By what runs, not by what it calls itself: Electron programs call themselves "Chromium".
    fn is_browser(&self) -> bool {
        [&self.binary, &self.app_id, &self.portal_app_id]
            .into_iter()
            .any(has_browser_word)
    }

    fn is_call_app(&self) -> bool {
        self.texts().into_iter().flatten().any(|name| {
            CALL_APPS_WHOLE.contains(&folded(name).as_str())
                || words(name).any(|word| CALL_APPS.contains(&without_version(&word)))
        })
    }

    /// Without a name and a binary, or with one that any program could have.
    pub(crate) fn is_unknown(&self) -> bool {
        let (Some(name), Some(binary)) = (known(&self.name), known(&self.binary)) else {
            return true;
        };
        let generic_binary = GENERIC_BINARIES.contains(&without_version(&binary));
        // A browser's name on something else: an Electron or CEF program
        let generic_name = without_version(&name) == "electron"
            || name == "webrtcvoiceengine"
            || WINE_LOADERS.contains(&name.as_str())
            || (has_browser_word(&self.name) && !self.is_browser());
        generic_binary || generic_name
    }

    fn runs_in_wine(&self) -> bool {
        known(&self.binary).is_some_and(|binary| WINE_LOADERS.contains(&binary.as_str()))
    }

    /// Whether both are the same program, by anything that says so. Too wide rather than too
    /// narrow: a match only ever excludes.
    fn same_program(&self, other: &Self) -> bool {
        let same = |a: &Option<String>, b: &Option<String>| {
            let (a, b) = (known(a), known(b));
            a.is_some() && a == b
        };
        // Two programs in Wine share the loader, and the sandbox's names if Steam runs in one.
        // One that gives no name of its own could be the other
        if self.runs_in_wine() && other.runs_in_wine() {
            let nameless = |identity: &Self| {
                known(&identity.name).is_none_or(|name| WINE_LOADERS.contains(&name.as_str()))
            };
            return same(&self.name, &other.name)
                || (self.pid.is_some() && self.pid == other.pid)
                || nameless(self)
                || nameless(other);
        }
        same(&self.name, &other.name)
            || same(&self.binary, &other.binary)
            || same(&self.app_id, &other.app_id)
            || same(&self.portal_app_id, &other.portal_app_id)
            || (self.pid.is_some() && self.pid == other.pid)
    }

    /// What its choices go by: the binary, or the name too where the binary runs many programs.
    /// Letters and digits, with an `@` between the two.
    pub(crate) fn key(&self) -> String {
        let name = known(&self.name).unwrap_or_default();
        let binary = known(&self.binary).unwrap_or_default();
        if self.runs_in_wine() {
            format!("{name}@wine")
        } else if INTERPRETERS.contains(&without_version(&binary)) {
            format!("{name}@{}", without_version(&binary))
        } else {
            binary
        }
    }

    /// Nothing to tell whose it is.
    fn is_anonymous(&self) -> bool {
        self.pid.is_none() && self.texts().into_iter().all(|name| known(name).is_none())
    }

    /// Named by one of `allowed` ([`folded`]): the whole name or binary, whatever the case.
    pub(crate) fn is_named_in(&self, allowed: &[String]) -> bool {
        [&self.name, &self.binary]
            .into_iter()
            .filter_map(known)
            .any(|name| allowed.contains(&name))
    }
}

/// Whether `folded` is the name of Wine's loader: it says nothing of what runs in it.
pub(crate) fn is_wine_loader(folded: &str) -> bool {
    WINE_LOADERS.contains(&folded)
}

/// Who records, and what: the owner of every recording stream.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    /// From a microphone
    pub microphone: Vec<Identity>,
    /// What an output or another program plays
    pub sound: Vec<Identity>,
}

/// What is decided of a stream, and what the person streaming is told with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub verdict: Verdict,
    pub browser: bool,
    /// It uses the microphone, or may be the one that does
    pub microphone: bool,
}

/// Whether `playback` may be captured now. `id` is its program's, for `choices`. The answer
/// changes when any of the others does: decide again then.
pub fn decide(playback: &Playback, id: &str, recording: &Recording, choices: &Choices) -> Decision {
    let program = &playback.identity;
    let browser = program.is_browser();
    // A recording that cannot be told whose it is may be the browser's, in a call
    let microphone = recording
        .microphone
        .iter()
        .any(|other| program.same_program(other) || (browser && other.is_anonymous()));
    let excluded = never(playback, recording).or_else(|| {
        let unknown = program.is_unknown();
        match choices.sound(program, id, unknown) {
            Some((false, true)) => Some(Reason::Option),
            Some((false, false)) => Some(Reason::TurnedOff),
            None if program.is_call_app() => Some(Reason::CallApp),
            None if unknown => Some(Reason::Unknown),
            _ if browser && microphone && !choices.in_call(program, id) => Some(Reason::InCall),
            _ => None,
        }
    });
    Decision {
        verdict: excluded.map_or(Verdict::Capture, Verdict::Exclude),
        browser,
        microphone,
    }
}

/// Why `playback` stays out whatever was chosen, if it does.
fn never(playback: &Playback, recording: &Recording) -> Option<Reason> {
    let program = &playback.identity;
    if program.is_discord() {
        return Some(Reason::Discord);
    }
    let mixer = known(&program.binary).is_some_and(|binary| MIXERS.contains(&binary.as_str()));
    if playback.in_link_group || mixer {
        return Some(Reason::Mixer);
    }
    let records = recording
        .sound
        .iter()
        .any(|other| program.same_program(other));
    records.then_some(Reason::RecordsSound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::choices::Change;

    fn program(name: &str, binary: &str) -> Identity {
        Identity {
            name: Some(name.to_owned()),
            binary: Some(binary.to_owned()),
            ..Default::default()
        }
    }

    fn playing(identity: Identity) -> Playback {
        Playback {
            identity,
            in_link_group: false,
        }
    }

    fn on_microphone(who: &[Identity]) -> Recording {
        Recording {
            microphone: who.to_vec(),
            ..Default::default()
        }
    }

    /// With the options `--audio-exclude`, `--audio-allow` and `--audio-allow-mic`.
    fn options(exclude: &[&str], allow: &[&str], in_call: &[&str]) -> Choices {
        let owned = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        Choices::new(&owned(exclude), &owned(allow), &owned(in_call)).expect("valid names")
    }

    fn verdict(identity: &Identity, recording: &Recording, choices: &Choices) -> Verdict {
        decide(
            &playing(identity.clone()),
            &identity.key(),
            recording,
            choices,
        )
        .verdict
    }

    /// With nothing recording and nothing chosen.
    fn alone(identity: Identity) -> Verdict {
        verdict(&identity, &Recording::default(), &Choices::default())
    }

    const OUT_IN_CALL: Verdict = Verdict::Exclude(Reason::InCall);

    #[test]
    fn test_ordinary_programs_are_captured() {
        for (name, binary) in [
            ("mpv", "mpv"),
            ("Spotify", "spotify"),
            ("SuperTuxKart", "supertuxkart"),
            ("PipeWire ALSA [game]", "game"),
            // As seen on this PC, 2026-12-26
            ("deadlock.exe", "wine64-preloader"),
            ("Phone Operator", "operator"),
        ] {
            assert_eq!(alone(program(name, binary)), Verdict::Capture, "{name}");
        }
    }

    #[test]
    fn test_vesktop_as_seen_on_this_pc_is_out() {
        // pw-dump, 2026-12-24 and 26: every name says vesktop, through pipewire-pulse
        let vesktop = Identity {
            node_name: Some("vesktop".to_owned()),
            pid: Some(2373),
            ..program("vesktop", "vesktop")
        };
        assert_eq!(alone(vesktop), Verdict::Exclude(Reason::Discord));
    }

    #[test]
    fn test_discord_is_out_by_any_one_of_its_names_in_any_case() {
        for identity in [
            // The official app: its voice, and its other sounds
            program("WEBRTC VoiceEngine", "Discord"),
            program("Chromium", "Discord"),
            program("Chromium", "DiscordCanary"),
            program("discord-ptb", "electron37"),
            program("DISCORD", "x"),
            program("Chromium", "VeskTop"),
            program("legcord", "electron"),
            program("WebCord", "webcord"),
            program("Chromium", "Equibop"),
            program("Discord.exe", "wine64-preloader"),
            program("DiscordCanary.exe", "wine"),
            Identity {
                portal_app_id: Some("com.discordapp.Discord".to_owned()),
                ..program("Chromium", "electron")
            },
            Identity {
                app_id: Some("dev.vencord.Vesktop".to_owned()),
                ..program("Game", "game")
            },
            // Incomplete, but what there is says Discord
            Identity {
                node_name: Some("Discord".to_owned()),
                ..Default::default()
            },
        ] {
            assert_eq!(
                alone(identity.clone()),
                Verdict::Exclude(Reason::Discord),
                "{identity:?}"
            );
        }
    }

    #[test]
    fn test_generic_clients_are_unknown() {
        for (name, binary) in [
            ("Chromium", "electron"),
            ("Chromium", "electron37"),
            ("My Player", "Electron"),
            ("Electron", "player"),
            ("electron37", "player"),
            // An Electron program under its own binary: could be a client not on the list
            ("Chromium", "someclient"),
            ("Google Chrome", "someclient"),
            // Steam's windows, as seen on this PC, 2026-12-26
            ("Chromium", "steamwebhelper"),
            // In Wine: only the loader's name, or a browser
            ("wine64-preloader", "wine64-preloader"),
            ("chrome.exe", "wine64-preloader"),
            ("WEBRTC VoiceEngine", "someclient"),
            ("Player", "WebKitWebProcess"),
            ("Player", "QtWebEngineProcess"),
        ] {
            let verdict = alone(program(name, binary));
            assert_eq!(
                verdict,
                Verdict::Exclude(Reason::Unknown),
                "{name}, {binary}"
            );
        }
    }

    #[test]
    fn test_an_incomplete_identity_is_unknown() {
        let mpv = program("mpv", "mpv");
        for identity in [
            Identity::default(),
            Identity {
                name: None,
                ..mpv.clone()
            },
            Identity {
                binary: None,
                ..mpv.clone()
            },
            // The other names do not make up for one missing
            Identity {
                binary: None,
                app_id: Some("io.mpv.Mpv".to_owned()),
                node_name: Some("mpv".to_owned()),
                pid: Some(10),
                ..mpv
            },
            program("", "mpv"),
            program("  ", "mpv"),
            program("mpv", "?"),
        ] {
            assert_eq!(
                alone(identity.clone()),
                Verdict::Exclude(Reason::Unknown),
                "{identity:?}"
            );
        }
    }

    #[test]
    fn test_browsers_are_in_unless_turned_off() {
        for (name, binary) in [
            ("Firefox", "firefox"),
            ("Google Chrome", "chrome"),
            ("Brave", "brave"),
        ] {
            let browser = program(name, binary);
            assert_eq!(alone(browser.clone()), Verdict::Capture, "{name}");
            let mut choices = Choices::default();
            choices.set(&browser.key(), Change::Sound(false));
            assert_eq!(
                verdict(&browser, &Recording::default(), &choices),
                Verdict::Exclude(Reason::TurnedOff),
                "{name}"
            );
        }
    }

    #[test]
    fn test_a_program_on_the_microphone_is_in_and_said_to_be_on_it() {
        // As seen on this PC, 2026-12-28: the game opens it for its voice chat
        let game = Identity {
            pid: Some(77),
            ..program("deadlock.exe", "wine64-preloader")
        };
        let by_pid = Identity {
            name: Some("other.exe".to_owned()),
            ..game.clone()
        };
        for recording in [game.clone(), by_pid] {
            let recording = on_microphone(&[recording]);
            let decision = decide(
                &playing(game.clone()),
                "deadlockexe@wine",
                &recording,
                &Choices::default(),
            );
            assert_eq!(decision.verdict, Verdict::Capture);
            assert!(decision.microphone);
        }
        let others = on_microphone(&[program("obs", "obs"), Identity::default()]);
        let decision = decide(&playing(game), "x", &others, &Choices::default());
        assert!(!decision.microphone, "someone else's");
    }

    #[test]
    fn test_a_browser_on_the_microphone_is_out_until_it_closes_it() {
        let browser = program("Firefox", "firefox");
        // Neither turning it on nor its option is the choice to keep it in a call
        let mut turned_on = Choices::default();
        turned_on.set("firefox", Change::Sound(true));
        for choices in [
            Choices::default(),
            options(&[], &["firefox"], &[]),
            turned_on,
        ] {
            let with = |who: &[Identity]| verdict(&browser, &on_microphone(who), &choices);
            assert_eq!(with(&[]), Verdict::Capture);
            assert_eq!(with(std::slice::from_ref(&browser)), OUT_IN_CALL);
            // By the binary alone: the recording may go by another name
            assert_eq!(
                with(&[program("AudioCallbackDriver", "FIREFOX")]),
                OUT_IN_CALL
            );
            // It may even say nothing of whose it is
            assert_eq!(with(&[Identity::default()]), OUT_IN_CALL);
            assert_eq!(with(&[program("vesktop", "vesktop")]), Verdict::Capture);
        }
    }

    #[test]
    fn test_a_browser_is_kept_in_a_call_only_by_the_choice_for_that() {
        let browser = program("Firefox", "firefox");
        let call = on_microphone(std::slice::from_ref(&browser));
        let mut chosen = Choices::default();
        chosen.set("firefox", Change::InCall(true));
        assert_eq!(verdict(&browser, &call, &chosen), Verdict::Capture);
        let option = options(&[], &[], &["Firefox"]);
        assert_eq!(verdict(&browser, &call, &option), Verdict::Capture);
        // Turned off, it is out in a call too
        chosen.set("firefox", Change::Sound(false));
        let off = Verdict::Exclude(Reason::TurnedOff);
        assert_eq!(verdict(&browser, &call, &chosen), off);
        // Another browser's choice is not this one's
        let other = program("Brave", "brave");
        let call = on_microphone(std::slice::from_ref(&other));
        assert_eq!(verdict(&other, &call, &option), OUT_IN_CALL);
    }

    #[test]
    fn test_apps_for_calls_are_out_until_turned_on() {
        let portal = |id: &str| Identity {
            portal_app_id: Some(id.to_owned()),
            ..program("App", "app")
        };
        for app in [
            program("ZOOM VoiceEngine", "zoom"),
            program("Chromium", "slack"),
            program("Chromium", "teams-for-linux"),
            program("Telegram Desktop", "telegram-desktop"),
            program("Chromium", "signal-desktop"),
            program("Mumble", "mumble"),
            program("TeamSpeak3", "ts3client_linux_amd64"),
            program("Zoom.exe", "wine64-preloader"),
            program("Chromium", "ferdium"),
            portal("org.telegram.desktop"),
            portal("org.signal.Signal"),
        ] {
            let out = Verdict::Exclude(Reason::CallApp);
            assert_eq!(alone(app.clone()), out, "{app:?}");
            let mut choices = Choices::default();
            choices.set(&app.key(), Change::Sound(true));
            // In a call as well: that is what it is for
            let call = on_microphone(std::slice::from_ref(&app));
            assert_eq!(verdict(&app, &call, &choices), Verdict::Capture, "{app:?}");
        }
        for game in ["Signal Tower", "Element TD 2", "Wire Works", "Zoombinis"] {
            assert_eq!(alone(program(game, "game")), Verdict::Capture, "{game}");
        }
    }

    #[test]
    fn test_an_unknown_program_is_turned_on_by_its_id_and_by_no_name() {
        let app = program("Chromium", "electron37");
        let named = options(&[], &["Chromium", "electron37"], &["Chromium"]);
        let out = Verdict::Exclude(Reason::Unknown);
        assert_eq!(verdict(&app, &Recording::default(), &named), out);
        let mut choices = Choices::default();
        choices.set("this:one", Change::Sound(true));
        let with =
            |id: &str| decide(&playing(app.clone()), id, &Recording::default(), &choices).verdict;
        assert_eq!(with("this:one"), Verdict::Capture);
        assert_eq!(with("this:other"), out);
    }

    #[test]
    fn test_nothing_chosen_lets_in_discord_or_other_programs_sound() {
        let discord = program("Chromium", "Discord");
        let effects = program("EasyEffects", "easyeffects");
        let loopback = program("mpv", "mpv");
        let recorder = program("OBS", "obs");
        for (identity, in_link_group, reason) in [
            (discord, false, Reason::Discord),
            (effects, false, Reason::Mixer),
            (loopback, true, Reason::Mixer),
            (recorder.clone(), false, Reason::RecordsSound),
        ] {
            // Every way there is to let it in, all at once
            let name = identity.name.clone().unwrap();
            let mut choices = options(&[], &[&name], &[&name]);
            let id = identity.key();
            choices.set(&id, Change::Sound(true));
            choices.set(&id, Change::InCall(true));
            choices.store(choices.saved().clone());
            let recording = Recording {
                microphone: vec![identity.clone()],
                sound: vec![recorder.clone()],
            };
            let playback = Playback {
                identity,
                in_link_group,
            };
            assert_eq!(
                decide(&playback, &id, &recording, &choices).verdict,
                Verdict::Exclude(reason)
            );
            assert!(reason.is_final());
        }
    }

    #[test]
    fn test_who_records_an_output_is_out_only_while_it_does() {
        let obs = program("OBS", "obs");
        let recording = Recording {
            sound: vec![program("OBS", "obs")],
            ..Default::default()
        };
        let choices = Choices::default();
        assert_eq!(
            verdict(&obs, &recording, &choices),
            Verdict::Exclude(Reason::RecordsSound)
        );
        assert_eq!(alone(obs), Verdict::Capture);
        let other = program("mpv", "mpv");
        assert_eq!(verdict(&other, &recording, &choices), Verdict::Capture);
    }

    #[test]
    fn test_a_wine_program_on_the_microphone_is_not_another() {
        let in_wine = |name: &str, pid: u32| Identity {
            pid: Some(pid),
            // Steam's flatpak gives it to every game
            portal_app_id: Some("com.valvesoftware.Steam".to_owned()),
            ..program(name, "wine64-preloader")
        };
        let game = playing(in_wine("deadlock.exe", 10));
        let uses = |who: Identity| {
            let recording = on_microphone(&[who]);
            decide(&game, "x", &recording, &Choices::default()).microphone
        };
        assert!(!uses(in_wine("other.exe", 20)));
        assert!(!uses(in_wine("Discord.exe", 20)));
        assert!(uses(in_wine("Deadlock.exe", 20)));
        assert!(uses(in_wine("other.exe", 10)));
        // One that does not say which program it is may be its own
        assert!(uses(in_wine("", 20)));
        assert!(uses(in_wine("wine64-preloader", 20)));
    }

    #[test]
    fn test_programs_that_share_a_binary_have_their_own_key() {
        for (name, binary, key) in [
            ("Firefox", "firefox-bin", "firefoxbin"),
            ("Deadlock.exe", "wine64-preloader", "deadlockexe@wine"),
            ("Other.exe", "wine", "otherexe@wine"),
            ("Minecraft", "java", "minecraft@java"),
            ("Player", "python3.13", "player@python3"),
        ] {
            let found = program(name, binary).key();
            // 3.13 folds to 313
            let key = key.replace("python3", "python");
            assert_eq!(found, key);
        }
    }
}
