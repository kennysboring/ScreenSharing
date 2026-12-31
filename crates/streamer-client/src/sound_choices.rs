//! What the person streaming chose of each program's sound, kept from one run to the next in
//! `~/.config/screensharing/audio-programs.json`: only this user can read it, and it is replaced
//! at once, never half written. What it says is only ever a wish: `audio_capture::rules` still
//! keeps out what no choice lets in.

use crate::{kept_file, settings};
use audio_capture::choices::{Choice, Saved, can_be_saved};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

const FILE_NAME: &str = "audio-programs.json";
const VERSION: u32 = 1;
const MAX_LEN: u64 = 256 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contents {
    version: u32,
    programs: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sound: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    in_call: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn from_env() -> Result<Self, String> {
        settings::folder().map(|folder| Self::at(folder.join(FILE_NAME)))
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What is stored: nothing if there is no file. An error if it is not one of ours, whole.
    pub fn load(&self) -> Result<Saved, String> {
        let Some(text) = kept_file::read(&self.path, MAX_LEN)? else {
            return Ok(Saved::new());
        };
        parse(&text)
    }

    /// Replaces what is stored: a new file beside it, then renamed over it.
    pub fn save(&self, saved: &Saved) -> io::Result<()> {
        kept_file::replace(&self.path, &text(saved))
    }
}

fn parse(text: &str) -> Result<Saved, String> {
    // Not serde's own message: it can quote the file
    let contents: Contents = serde_json::from_str(text)
        .map_err(|e| format!("not valid at line {}, column {}", e.line(), e.column()))?;
    if contents.version != VERSION {
        return Err(format!("version {} is not known", contents.version));
    }
    if !contents.programs.keys().all(|id| can_be_saved(id)) {
        return Err("a program's id is not valid".to_owned());
    }
    let choice = |entry: Entry| Choice {
        sound: entry.sound,
        in_call: entry.in_call,
    };
    let programs = contents.programs.into_iter();
    Ok(programs.map(|(id, entry)| (id, choice(entry))).collect())
}

fn text(saved: &Saved) -> String {
    let entry = |choice: &Choice| Entry {
        sound: choice.sound,
        in_call: choice.in_call,
    };
    let contents = Contents {
        version: VERSION,
        programs: saved
            .iter()
            .map(|(id, choice)| (id.clone(), entry(choice)))
            .collect(),
    };
    serde_json::to_string_pretty(&contents).expect("names and booleans") + "\n"
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::{
        env, fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    /// A new folder, removed with it.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new() -> Self {
            let name = format!("sound-choices-{:016x}", rand::random::<u64>());
            let path = env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub fn store(&self) -> Store {
            Store::at(self.0.join("config").join(FILE_NAME))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn some() -> Saved {
        let choice = |sound, in_call| Choice { sound, in_call };
        Saved::from([
            ("deadlockexe@wine".to_owned(), choice(Some(false), None)),
            ("firefox".to_owned(), choice(None, Some(true))),
        ])
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn test_what_is_saved_is_loaded_and_only_the_user_can_read_it() {
        let folder = Folder::new();
        let store = folder.store();
        assert_eq!(store.load(), Ok(Saved::new()), "no file yet");
        for saved in [some(), Saved::new(), some()] {
            store.save(&saved).unwrap();
            assert_eq!(store.load(), Ok(saved));
        }
        assert_eq!(mode(store.path()), 0o600);
        let dir = store.path().parent().unwrap();
        assert_eq!(mode(dir), 0o700);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1, "nothing left over");
        // One that others can read is closed to them
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(store.load(), Ok(some()));
        assert_eq!(mode(store.path()), 0o600);
    }

    #[test]
    fn test_a_file_that_is_not_valid_is_an_error_that_does_not_quote_it() {
        let folder = Folder::new();
        let store = folder.store();
        store.save(&some()).unwrap();
        for wrong in [
            "",
            "SECRET",
            "[]",
            r#"{"version":1}"#,
            r#"{"version":2,"programs":{}}"#,
            r#"{"version":1,"programs":{},"SECRET":1}"#,
            r#"{"version":1,"programs":{"mpv":{"sound":"SECRET"}}}"#,
            r#"{"version":1,"programs":{"mpv":{"SECRET":true}}}"#,
            r#"{"version":1,"programs":{"this:SECRET":{"sound":true}}}"#,
            r#"{"version":1,"programs":{"mpv":{"sound":true}}"#,
        ] {
            fs::write(store.path(), wrong).unwrap();
            let error = store.load().expect_err(wrong);
            assert!(!error.contains("SECRET"), "{error}");
        }
        fs::write(store.path(), " ".repeat(MAX_LEN as usize + 1)).unwrap();
        assert!(store.load().is_err());
        fs::write(store.path(), [0xff, 0xfe]).unwrap();
        assert!(store.load().is_err());
        // A link is not followed, to read or to write
        let other = folder.0.join("other");
        fs::write(&other, text(&some())).unwrap();
        fs::remove_file(store.path()).unwrap();
        symlink(&other, store.path()).unwrap();
        assert!(store.load().is_err());
        store.save(&Saved::new()).unwrap();
        assert_eq!(store.load(), Ok(Saved::new()));
        assert_eq!(fs::read_to_string(&other).unwrap(), text(&some()));
    }
}
