//! What the person streaming chose of the programs' sound, and which choice counts. In order:
//! 1. what [`crate::rules`] never lets in: no choice gets that far;
//! 2. what was switched while streaming;
//! 3. the options: `--audio-exclude`, then `--audio-allow` and `--audio-allow-mic`;
//! 4. what is stored from other times;
//! 5. the rules' own default.

use crate::rules::{Identity, folded, is_discord_name, is_wine_loader};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

/// The start of the id of a program that cannot be told from others: that one process's, and no
/// stored choice has it.
pub(crate) const THIS_ONE: &str = "this:";
const MAX_ID: usize = 200;

/// What was chosen of one program; `None` where nothing was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Choice {
    pub sound: Option<bool>,
    /// A browser's: to stay in even while it uses the microphone
    pub in_call: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Sound(bool),
    InCall(bool),
}

/// By the program's id.
pub type Saved = BTreeMap<String, Choice>;

/// Whether `id` can be a stored choice's.
pub fn can_be_saved(id: &str) -> bool {
    (1..=MAX_ID).contains(&id.len()) && id.chars().all(|c| c == '@' || c.is_alphanumeric())
}

#[derive(Debug, Clone, Default)]
pub struct Choices {
    exclude: Vec<String>,
    allow: Vec<String>,
    allow_in_call: Vec<String>,
    switched: Saved,
    saved: Saved,
}

impl Choices {
    /// From the options, each a list of programs' names or binaries. `exclude`: out. `allow`: in.
    /// `allow_in_call`: in, even while they use the microphone. An error, for the person
    /// streaming, if one to let in is a Discord client (it would stay out anyway, but they must
    /// know), or any is Wine's loader (it would be everything that runs in Wine).
    pub fn new(
        exclude: &[String],
        allow: &[String],
        allow_in_call: &[String],
    ) -> Result<Self, String> {
        let list = |names: &[String]| {
            names
                .iter()
                .map(|name| match folded(name) {
                    folded if folded.is_empty() => Err(format!("{name:?} is not a program's name")),
                    folded if is_wine_loader(&folded) => Err(format!(
                        "{name:?} runs every Wine and Proton program: give the program's own \
                         name, like \"game.exe\""
                    )),
                    folded => Ok(folded),
                })
                .collect::<Result<Vec<_>, _>>()
        };
        if let Some(name) = allow
            .iter()
            .chain(allow_in_call)
            .find(|n| is_discord_name(n))
        {
            return Err(format!(
                "{name:?} is a Discord client: its sound is never captured"
            ));
        }
        Ok(Self {
            exclude: list(exclude)?,
            allow: list(allow)?,
            allow_in_call: list(allow_in_call)?,
            ..Default::default()
        })
    }

    /// What is stored from other times.
    pub fn store(&mut self, saved: Saved) {
        self.saved = saved;
    }

    /// What to store now.
    pub fn saved(&self) -> &Saved {
        &self.saved
    }

    /// Switches a program now. Whether there is something new to store.
    pub fn set(&mut self, id: &str, change: Change) -> bool {
        let apply = |choice: &mut Choice| match change {
            Change::Sound(on) => choice.sound = Some(on),
            Change::InCall(on) => choice.in_call = Some(on),
        };
        apply(self.switched.entry(id.to_owned()).or_default());
        if !can_be_saved(id) {
            return false;
        }
        apply(self.saved.entry(id.to_owned()).or_default());
        true
    }

    /// Whether `program` was chosen to be in or out, and whether by an option. `unknown`: its name
    /// is not its own, so letting that name in would let in others.
    pub(crate) fn sound(
        &self,
        program: &Identity,
        id: &str,
        unknown: bool,
    ) -> Option<(bool, bool)> {
        let of = |choices: &Saved| choices.get(id).and_then(|choice| choice.sound);
        if let Some(on) = of(&self.switched) {
            return Some((on, false));
        }
        if program.is_named_in(&self.exclude) {
            return Some((false, true));
        }
        let allowed = program.is_named_in(&self.allow) || program.is_named_in(&self.allow_in_call);
        if allowed && !unknown {
            return Some((true, true));
        }
        of(&self.saved).map(|on| (on, false))
    }

    /// Whether the browser `program` was chosen to stay in while it uses the microphone.
    pub(crate) fn in_call(&self, program: &Identity, id: &str) -> bool {
        let of = |choices: &Saved| choices.get(id).and_then(|choice| choice.in_call);
        of(&self.switched)
            .or_else(|| program.is_named_in(&self.allow_in_call).then_some(true))
            .or_else(|| of(&self.saved))
            .unwrap_or(false)
    }
}

/// The choices, switched by one thread while another captures.
#[derive(Debug, Clone, Default)]
pub struct Shared(Arc<(Mutex<Choices>, AtomicU64)>);

impl Shared {
    pub fn new(choices: Choices) -> Self {
        Self(Arc::new((Mutex::new(choices), AtomicU64::new(0))))
    }

    fn lock(&self) -> MutexGuard<'_, Choices> {
        // Nothing that can panic runs with it locked
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// [`Choices::set`]: what to store now, if that changed. Once it returns, the capture lets out
    /// nothing more of a program switched off.
    pub fn set(&self, id: &str, change: Change) -> Option<Saved> {
        let mut choices = self.lock();
        let save = choices.set(id, change).then(|| choices.saved().clone());
        self.0.1.fetch_add(1, Ordering::Release);
        save
    }

    /// Goes up with every change.
    pub fn version(&self) -> u64 {
        self.0.1.load(Ordering::Acquire)
    }

    pub fn get(&self) -> Choices {
        self.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn firefox() -> Identity {
        Identity {
            name: Some("Firefox".to_owned()),
            binary: Some("firefox".to_owned()),
            ..Default::default()
        }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|&n| n.to_owned()).collect()
    }

    fn stored(choice: Choice) -> Saved {
        Saved::from([("firefox".to_owned(), choice)])
    }

    #[test]
    fn test_switched_now_then_options_then_stored_then_the_default() {
        let sound = |choices: &Choices| choices.sound(&firefox(), "firefox", false);
        let mut choices = Choices::default();
        assert_eq!(sound(&choices), None, "the default");
        for on in [true, false] {
            choices.store(stored(Choice {
                sound: Some(on),
                in_call: None,
            }));
            assert_eq!(sound(&choices), Some((on, false)), "stored");
        }
        // An option wins over what is stored, both ways, by the name or the binary
        let mut allow = Choices::new(&[], &names(&["FIREFOX"]), &[]).unwrap();
        allow.store(choices.saved().clone());
        assert_eq!(sound(&allow), Some((true, true)));
        let on = stored(Choice {
            sound: Some(true),
            in_call: None,
        });
        // And to exclude wins over to allow
        let both = names(&["Firefox"]);
        let mut exclude = Choices::new(&both, &both, &both).unwrap();
        exclude.store(on);
        assert_eq!(sound(&exclude), Some((false, true)));
        // The panel's switch wins over the options, and is stored
        assert!(exclude.set("firefox", Change::Sound(true)));
        assert_eq!(sound(&exclude), Some((true, false)));
        assert!(allow.set("firefox", Change::Sound(false)));
        assert_eq!(sound(&allow), Some((false, false)));
        assert_eq!(allow.saved()["firefox"].sound, Some(false));
    }

    #[test]
    fn test_to_stay_in_a_call_has_the_same_order_and_is_apart() {
        let in_call = |choices: &Choices| choices.in_call(&firefox(), "firefox");
        let mut choices = Choices::new(&[], &names(&["firefox"]), &[]).unwrap();
        choices.set("firefox", Change::Sound(true));
        assert!(!in_call(&choices), "to be in is not to stay in a call");
        choices.store(stored(Choice {
            sound: None,
            in_call: Some(true),
        }));
        assert!(in_call(&choices), "stored");
        choices.set("firefox", Change::InCall(false));
        assert!(!in_call(&choices), "switched");
        let mut option = Choices::new(&[], &[], &names(&["firefox"])).unwrap();
        option.store(stored(Choice {
            sound: None,
            in_call: Some(false),
        }));
        assert!(in_call(&option), "the option over what is stored");
        option.set("firefox", Change::InCall(false));
        assert!(!in_call(&option));
    }

    #[test]
    fn test_what_is_for_one_process_is_not_stored() {
        let mut choices = Choices::default();
        let id = format!("{THIS_ONE}chromium:electron::42");
        assert!(!choices.set(&id, Change::Sound(true)));
        assert!(choices.saved().is_empty());
        assert_eq!(choices.sound(&firefox(), &id, true), Some((true, false)));
        for id in ["", "a b", "x\n", "../x", &"a".repeat(MAX_ID + 1)] {
            assert!(!can_be_saved(id), "{id:?}");
        }
        assert!(can_be_saved("deadlockexe@wine"));
    }

    #[test]
    fn test_names_that_an_option_refuses() {
        for name in [
            "discord",
            "DISCORD-canary",
            "VeskTop",
            "com.discordapp.Discord",
        ] {
            let name = names(&[name]);
            for result in [Choices::new(&[], &name, &[]), Choices::new(&[], &[], &name)] {
                assert!(result.unwrap_err().contains("never captured"));
            }
            // Leaving it out is what happens anyway
            assert!(Choices::new(&name, &[], &[]).is_ok());
        }
        for (name, why) in [
            ("wine64-preloader", "own name"),
            ("Wine", "own name"),
            ("", "not a program's name"),
            (" - ", "not a program's name"),
        ] {
            let name = names(&[name]);
            for result in [
                Choices::new(&name, &[], &[]),
                Choices::new(&[], &name, &[]),
                Choices::new(&[], &[], &name),
            ] {
                assert!(result.unwrap_err().contains(why), "{name:?}");
            }
        }
    }

    #[test]
    fn test_a_shared_change_is_seen_and_says_what_to_store() {
        let shared = Shared::default();
        let other = shared.clone();
        let before = other.version();
        let saved = shared.set("mpv", Change::Sound(false)).expect("to store");
        assert_eq!(saved["mpv"].sound, Some(false));
        assert_ne!(other.version(), before);
        assert_eq!(other.get().saved(), &saved);
        assert_eq!(shared.set("this:x", Change::Sound(true)), None);
    }
}
