//! Which programs' sound may go into the stream.
//!
//! The person streaming is in a Discord call with the viewers: if Discord's sound were captured,
//! they would hear their own voices back, late. So the rules fail closed: a program is captured
//! only if every rule lets it through, and what cannot be told apart stays out. In order:
//! 1. a known Discord client is out, by any of its names, and no option lets it in;
//! 2. a program that plays other programs' sound (a loopback, an equalizer) is out: Discord's
//!    could be in it;
//! 3. a program without a name and a binary, or with only generic ones (Electron's, Chromium's
//!    in something that is not a browser), is out: it could be a Discord client;
//! 4. a browser is out unless allowed by name: Discord can run in a tab, and the tabs cannot be
//!    told apart;
//! 5. a program using the microphone is out: it may be a call. One that is not a browser can be
//!    allowed by name; a browser cannot, since the call may be Discord's, in a tab.
//!
//! Pure functions over what the audio server says of each stream: no PipeWire here.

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Discord,
    Mixer,
    Unknown,
    Browser,
    Microphone,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Discord => "Discord",
            Self::Mixer => "plays other programs' sound",
            Self::Unknown => "unknown program",
            Self::Browser => "browser, not allowed",
            Self::Microphone => "using the microphone",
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

/// Lower case, letters and digits only.
fn folded(name: &str) -> String {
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

fn is_discord_name(name: &str) -> bool {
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

    /// Without a name and a binary, or with one that any program could have.
    fn is_unknown(&self) -> bool {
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

    /// Nothing to tell whose it is.
    fn is_anonymous(&self) -> bool {
        self.pid.is_none() && self.texts().into_iter().all(|name| known(name).is_none())
    }

    /// Named by one of `allowed` ([`folded`]): the whole name or binary, whatever the case.
    fn is_named_in(&self, allowed: &[String]) -> bool {
        [&self.name, &self.binary]
            .into_iter()
            .filter_map(known)
            .any(|name| allowed.contains(&name))
    }
}

/// The programs let in by name, by the person streaming.
#[derive(Debug, Clone, Default)]
pub struct Allowed {
    browsers: Vec<String>,
    microphone: Vec<String>,
}

impl Allowed {
    /// `browsers`: the browsers to capture. `microphone`: the programs to capture even while they
    /// use the microphone; it does nothing for a browser. An error, for the person streaming, if
    /// one of them is a Discord client (it would stay out anyway, but they must know) or Wine's
    /// loader (it would let in everything that runs in Wine).
    pub fn new(browsers: &[String], microphone: &[String]) -> Result<Self, String> {
        let list = |names: &[String]| {
            names
                .iter()
                .map(|name| {
                    if is_discord_name(name) {
                        return Err(format!(
                            "{name:?} is a Discord client: its sound is never captured"
                        ));
                    }
                    match folded(name) {
                        folded if folded.is_empty() => {
                            Err(format!("{name:?} is not a program's name"))
                        }
                        folded if WINE_LOADERS.contains(&folded.as_str()) => Err(format!(
                            "{name:?} runs every Wine and Proton program: give the program's own \
                             name, like \"game.exe\""
                        )),
                        folded => Ok(folded),
                    }
                })
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Self {
            browsers: list(browsers)?,
            microphone: list(microphone)?,
        })
    }
}

/// Whether `playback` may be captured now. `recording`: who every stream recording from a
/// microphone belongs to. The answer changes when either does: decide again then.
pub fn decide(playback: &Playback, recording: &[Identity], allowed: &Allowed) -> Verdict {
    let program = &playback.identity;
    if program.is_discord() {
        return Verdict::Exclude(Reason::Discord);
    }
    let mixer = known(&program.binary).is_some_and(|binary| MIXERS.contains(&binary.as_str()));
    if playback.in_link_group || mixer {
        return Verdict::Exclude(Reason::Mixer);
    }
    if program.is_unknown() {
        return Verdict::Exclude(Reason::Unknown);
    }
    let browser = program.is_browser();
    if browser && !program.is_named_in(&allowed.browsers) {
        return Verdict::Exclude(Reason::Browser);
    }
    // A recording that cannot be told whose it is may be the browser's, in a call. No option lets
    // a browser on the microphone in: the call may be Discord's, in a tab
    let on_microphone = recording
        .iter()
        .any(|other| program.same_program(other) || (browser && other.is_anonymous()));
    if on_microphone && (browser || !program.is_named_in(&allowed.microphone)) {
        return Verdict::Exclude(Reason::Microphone);
    }
    Verdict::Capture
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn allowed(browsers: &[&str], microphone: &[&str]) -> Allowed {
        let owned = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        Allowed::new(&owned(browsers), &owned(microphone)).expect("no Discord client")
    }

    /// With nothing recording and nothing allowed.
    fn alone(identity: Identity) -> Verdict {
        decide(&playing(identity), &[], &Allowed::default())
    }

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
    fn test_no_option_lets_a_generic_client_in() {
        let all = allowed(&["Chromium", "electron"], &["Chromium", "electron"]);
        let verdict = decide(&playing(program("Chromium", "electron")), &[], &all);
        assert_eq!(verdict, Verdict::Exclude(Reason::Unknown));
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
    fn test_browsers_are_out_unless_allowed_by_name() {
        for (name, binary, option) in [
            ("Firefox", "firefox", "firefox"),
            ("Firefox", "firefox-bin", "FIREFOX"),
            ("Google Chrome", "chrome", "google-chrome"),
            ("Chromium", "chromium", "Chromium"),
            ("Brave", "brave", "brave"),
        ] {
            let browser = playing(program(name, binary));
            let verdict = |allowed: &Allowed| decide(&browser, &[], allowed);
            assert_eq!(
                verdict(&Allowed::default()),
                Verdict::Exclude(Reason::Browser),
                "{name}"
            );
            assert_eq!(
                verdict(&allowed(&[option], &[])),
                Verdict::Capture,
                "{name}"
            );
            // Another browser's name, or the option for the microphone, does not
            for other in [allowed(&["epiphany"], &[]), allowed(&[], &[option])] {
                assert_eq!(verdict(&other), Verdict::Exclude(Reason::Browser), "{name}");
            }
        }
        let flatpak = Identity {
            portal_app_id: Some("com.brave.Browser".to_owned()),
            ..program("Player", "player")
        };
        assert_eq!(alone(flatpak), Verdict::Exclude(Reason::Browser));
    }

    #[test]
    fn test_an_allowed_browser_that_opens_the_microphone_goes_out_until_it_closes_it() {
        let browser = playing(program("Firefox", "firefox"));
        let allow = allowed(&["firefox"], &[]);
        let verdict = |recording: &[Identity]| decide(&browser, recording, &allow);
        assert_eq!(verdict(&[]), Verdict::Capture);
        let on_microphone = Verdict::Exclude(Reason::Microphone);
        assert_eq!(verdict(&[program("Firefox", "firefox")]), on_microphone);
        // By the binary alone, or the process: the recording may go by another name
        assert_eq!(
            verdict(&[program("AudioCallbackDriver", "FIREFOX")]),
            on_microphone
        );
        // It may even say nothing of whose it is
        assert_eq!(verdict(&[Identity::default()]), on_microphone);
        // Another program's recording is not the browser's
        assert_eq!(verdict(&[program("vesktop", "vesktop")]), Verdict::Capture);
        assert_eq!(verdict(&[]), Verdict::Capture);
    }

    #[test]
    fn test_a_program_on_the_microphone_is_out_unless_allowed_by_name() {
        let game = Identity {
            pid: Some(77),
            ..program("Game", "game.x86_64")
        };
        let playback = playing(game.clone());
        let by_pid = Identity {
            pid: Some(77),
            ..Default::default()
        };
        for recording in [game, by_pid] {
            let verdict =
                |allowed: &Allowed| decide(&playback, std::slice::from_ref(&recording), allowed);
            let out = Verdict::Exclude(Reason::Microphone);
            assert_eq!(verdict(&Allowed::default()), out);
            assert_eq!(verdict(&allowed(&[], &["other"])), out);
            assert_eq!(
                verdict(&allowed(&["game"], &[])),
                out,
                "the browsers' option"
            );
            assert_eq!(verdict(&allowed(&[], &["GAME"])), Verdict::Capture);
        }
        // Someone else's recording, even an anonymous one, does not stop a game
        let others = [program("obs", "obs"), Identity::default()];
        assert_eq!(
            decide(&playback, &others, &Allowed::default()),
            Verdict::Capture
        );
    }

    #[test]
    fn test_a_wine_program_on_the_microphone_does_not_take_another_out() {
        let in_wine = |name: &str, pid: u32| Identity {
            pid: Some(pid),
            // Steam's flatpak gives it to every game
            portal_app_id: Some("com.valvesoftware.Steam".to_owned()),
            ..program(name, "wine64-preloader")
        };
        let game = playing(in_wine("deadlock.exe", 10));
        let verdict =
            |recording: &[Identity], names: &[&str]| decide(&game, recording, &allowed(&[], names));
        let out = Verdict::Exclude(Reason::Microphone);
        assert_eq!(verdict(&[in_wine("other.exe", 20)], &[]), Verdict::Capture);
        assert_eq!(
            verdict(&[in_wine("Discord.exe", 20)], &[]),
            Verdict::Capture
        );
        // Its own, by the name or the process
        assert_eq!(verdict(&[in_wine("Deadlock.exe", 20)], &[]), out);
        assert_eq!(verdict(&[in_wine("other.exe", 10)], &[]), out);
        // One that does not say which program it is may be its own
        assert_eq!(verdict(&[in_wine("", 20)], &[]), out);
        assert_eq!(verdict(&[in_wine("wine64-preloader", 20)], &[]), out);
        // The option takes the game's name, and only the game's
        let own = [in_wine("deadlock.exe", 10)];
        assert_eq!(verdict(&own, &["deadlock.exe"]), Verdict::Capture);
        assert_eq!(verdict(&own, &["other.exe"]), out);
    }

    #[test]
    fn test_wines_loader_cannot_be_allowed() {
        for name in ["wine64-preloader", "Wine-Preloader", "wine", "wine64"] {
            let names = [name.to_owned()];
            for result in [Allowed::new(&names, &[]), Allowed::new(&[], &names)] {
                let e = result.expect_err(name);
                assert!(e.contains("own name"), "{e}");
            }
        }
    }

    #[test]
    fn test_no_option_lets_in_a_browser_on_the_microphone() {
        for (name, binary) in [("Firefox", "firefox"), ("Google Chrome", "chrome")] {
            let browser = program(name, binary);
            // In both options, by its name and by its binary
            let both = allowed(&[name, binary], &[name, binary]);
            let verdict =
                |recording: &[Identity]| decide(&playing(browser.clone()), recording, &both);
            assert_eq!(verdict(&[]), Verdict::Capture, "{name}: not recording");
            for recording in [
                browser.clone(),
                program("Other name", binary),
                // A recording that says nothing of whose it is
                Identity::default(),
            ] {
                assert_eq!(
                    verdict(std::slice::from_ref(&recording)),
                    Verdict::Exclude(Reason::Microphone),
                    "{name}: {recording:?}"
                );
            }
        }
    }

    #[test]
    fn test_discord_cannot_be_allowed() {
        // By its own name: refused, for either option and in any case
        for name in [
            "discord",
            "Discord",
            "DISCORD-canary",
            "vesktop",
            "VeskTop",
            "com.discordapp.Discord",
        ] {
            let names = [name.to_owned()];
            for result in [Allowed::new(&names, &[]), Allowed::new(&[], &names)] {
                let e = result.expect_err(name);
                assert!(e.contains("never captured"), "{e}");
            }
        }
        // By a name it shares: accepted, and Discord stays out
        let all = allowed(
            &["Chromium", "WEBRTC VoiceEngine"],
            &["Chromium", "WEBRTC VoiceEngine"],
        );
        for name in ["Chromium", "WEBRTC VoiceEngine"] {
            let discord = program(name, "Discord");
            for recording in [vec![], vec![discord.clone()]] {
                let verdict = decide(&playing(discord.clone()), &recording, &all);
                assert_eq!(verdict, Verdict::Exclude(Reason::Discord));
            }
        }
    }

    #[test]
    fn test_an_empty_name_cannot_be_allowed() {
        assert!(Allowed::new(&["".to_owned()], &[]).is_err());
        assert!(Allowed::new(&[], &[" - ".to_owned()]).is_err());
    }

    #[test]
    fn test_what_plays_other_programs_sound_is_out() {
        let loopback = Playback {
            identity: program("mpv", "mpv"),
            in_link_group: true,
        };
        let verdict = decide(&loopback, &[], &allowed(&["mpv"], &["mpv"]));
        assert_eq!(verdict, Verdict::Exclude(Reason::Mixer));
        for (name, binary) in [
            ("EasyEffects", "easyeffects"),
            ("Loopback", "pw-loopback"),
            ("Loopback", "pipewire"),
        ] {
            assert_eq!(
                alone(program(name, binary)),
                Verdict::Exclude(Reason::Mixer),
                "{binary}"
            );
        }
    }
}
