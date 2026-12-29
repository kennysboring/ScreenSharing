//! What the person streaming chose of each program's sound, kept from one run to the next in
//! `~/.config/screensharing/audio-programs.json`: only this user can read it, and it is replaced
//! at once, never half written. What it says is only ever a wish: `audio_capture::rules` still
//! keeps out what no choice lets in.

use audio_capture::choices::{Choice, Saved, can_be_saved};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const APP_DIR: &str = "screensharing";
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

/// `$XDG_CONFIG_HOME/screensharing/audio-programs.json`, or in `$HOME/.config`. Relative paths are
/// ignored, as the XDG spec says.
fn path_in(config: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let absolute = |dir: Option<&OsStr>| dir.map(PathBuf::from).filter(|p| p.is_absolute());
    let config = absolute(config).or_else(|| Some(absolute(home)?.join(".config")))?;
    Some(config.join(APP_DIR).join(FILE_NAME))
}

#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn from_env() -> Result<Self, String> {
        let var = |name| env::var_os(name);
        path_in(var("XDG_CONFIG_HOME").as_deref(), var("HOME").as_deref())
            .map(Self::at)
            .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is an absolute path".to_owned())
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What is stored: nothing if there is no file. An error if it is not one of ours, whole.
    pub fn load(&self) -> Result<Saved, String> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path);
        let file = match file {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Saved::new()),
            file => file.map_err(|e| e.to_string())?,
        };
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("not a regular file".to_owned());
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("others can read it, and that cannot be changed: {e}"))?;
        }
        let mut text = String::new();
        let mut file = file.take(MAX_LEN + 1);
        file.read_to_string(&mut text).map_err(|e| e.to_string())?;
        if text.len() as u64 > MAX_LEN {
            return Err("too long".to_owned());
        }
        parse(&text)
    }

    /// Replaces what is stored: a new file beside it, then renamed over it.
    pub fn save(&self, saved: &Saved) -> io::Result<()> {
        let dir = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let temp = dir.join(format!(".{FILE_NAME}.{:016x}.tmp", rand::random::<u64>()));
        let write = || -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(text(saved).as_bytes())?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        // The rename lasts only once the folder is written too
        File::open(dir)?.sync_all()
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
    use std::os::unix::fs::symlink;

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

    #[test]
    fn test_where_it_is() {
        let path = |config: Option<&str>, home: Option<&str>| {
            path_in(config.map(OsStr::new), home.map(OsStr::new))
        };
        let in_home = Some(PathBuf::from(
            "/home/a/.config/screensharing/audio-programs.json",
        ));
        assert_eq!(path(None, Some("/home/a")), in_home);
        assert_eq!(path(Some("relative"), Some("/home/a")), in_home);
        assert_eq!(
            path(Some("/c"), Some("/home/a")),
            Some(PathBuf::from("/c/screensharing/audio-programs.json"))
        );
        assert_eq!(path(None, None), None);
    }
}
