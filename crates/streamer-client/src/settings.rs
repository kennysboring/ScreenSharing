//! What the program opened by its icon needs, and nobody can type then, in
//! `~/.config/screensharing/`: `server.conf`, written by the person, with the server's address and
//! where the file with the room secret is, and `panel.json`, with the last choices on the panel.
//!
//! Without the first, the server is the one that the program was compiled for: the value that
//! `SCREENSHARING_BUILD_SERVER` had then, which is in no file of the repository. Without a secret,
//! only a server in the open mode makes a room.
//!
//! ```text
//! # A comment
//! server = https://stream.example
//! secret_file = ~/.config/screensharing/room-secret
//! ```
//!
//! For tests, `test_video = yes` sends the test video and not the screen. What a wrong file says is
//! never repeated: the secret itself may have been put there by mistake.

use crate::{
    desk::Choice,
    kept_file,
    mode::Mode,
    signaling::ServerAddr,
    trouble::{Kind, Trouble},
};
use common::secret::{self, Secret};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    path::PathBuf,
};

/// The server of who has not written another. `None`: compiled without one.
const BUILT_IN: Option<&str> = option_env!("SCREENSHARING_BUILD_SERVER");
const APP_DIR: &str = "screensharing";
const SERVER_FILE: &str = "server.conf";
const CHOICE_FILE: &str = "panel.json";
const MAX_LEN: u64 = 16 * 1024;
const VERSION: u32 = 1;

/// The folder of all of it: in `$XDG_CONFIG_HOME`, or in `$HOME/.config`. Relative paths are
/// ignored, as the XDG spec says.
pub fn folder_in(config: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let absolute = |dir: Option<&OsStr>| dir.map(PathBuf::from).filter(|p| p.is_absolute());
    let config = absolute(config).or_else(|| Some(absolute(home)?.join(".config")))?;
    Some(config.join(APP_DIR))
}

pub fn folder() -> Result<PathBuf, String> {
    let var = |name| env::var_os(name);
    folder_in(var("XDG_CONFIG_HOME").as_deref(), var("HOME").as_deref())
        .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is an absolute path".to_owned())
}

#[derive(Debug, Clone)]
pub struct Settings {
    folder: PathBuf,
    home: Option<PathBuf>,
    /// [`BUILT_IN`], or another in a test
    built_in: Option<&'static str>,
}

/// The lines of `server.conf`.
#[derive(Debug, Default, PartialEq)]
struct Lines {
    server: Option<String>,
    secret_file: Option<String>,
    test_video: bool,
}

impl Settings {
    pub fn from_env() -> Result<Self, String> {
        Ok(Self {
            folder: folder()?,
            home: env::var_os("HOME").map(PathBuf::from),
            built_in: BUILT_IN.map(str::trim).filter(|server| !server.is_empty()),
        })
    }

    fn lines(&self) -> Result<Lines, Trouble> {
        let path = self.folder.join(SERVER_FILE);
        let wrong =
            |why: &str| Trouble::new(Kind::SettingsWrong, format!("{}: {why}", path.display()));
        let file = match File::open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.built_in.is_some() => {
                return Ok(Lines::default());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let why = format!("{}: there is no such file", path.display());
                return Err(Trouble::new(Kind::SettingsMissing, why));
            }
            file => file.map_err(|e| wrong(&e.to_string()))?,
        };
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err(wrong("not a regular file"));
        }
        let mut text = String::new();
        let mut file = file.take(MAX_LEN + 1);
        file.read_to_string(&mut text)
            .map_err(|e| wrong(&e.to_string()))?;
        if text.len() as u64 > MAX_LEN {
            return Err(wrong("too long"));
        }
        parse(&text).map_err(|why| wrong(&why))
    }

    /// Whether the test video goes in the screen's place. A wrong file is told of by [`Self::find`].
    pub fn test_video(&self) -> bool {
        self.lines().is_ok_and(|lines| lines.test_video)
    }

    /// The server, and the room secret if there is one, as the files say now.
    pub fn find(&self) -> Result<(ServerAddr, Option<Secret>), Trouble> {
        let path = self.folder.join(SERVER_FILE);
        let wrong =
            |why: &str| Trouble::new(Kind::SettingsWrong, format!("{}: {why}", path.display()));
        let Lines {
            server,
            secret_file,
            ..
        } = self.lines()?;
        let server = match server {
            Some(server) => server,
            None => {
                let server = self.built_in.map(str::to_owned);
                server.ok_or_else(|| wrong("it has no line `server = ...`"))?
            }
        };
        // Not the parser's own message: it repeats the text
        let server = ServerAddr::parse(&server).map_err(|_| {
            wrong(
                "`server` is not an address to use: https:// and the server's name (http:// only \
                 with a private IP), without a path",
            )
        })?;
        let Some(secret_file) = secret_file else {
            return Ok((server, None));
        };
        let secret_file = self
            .absolute(&secret_file)
            .ok_or_else(|| wrong("`secret_file` is not a path from / or ~/"))?;
        let secret = secret::load(None, Some(secret_file.as_os_str()), None)
            .map_err(|why| Trouble::new(Kind::SecretWrong, why))?;
        Ok((server, Some(secret)))
    }

    fn absolute(&self, path: &str) -> Option<PathBuf> {
        let path = match path.strip_prefix("~/") {
            Some(in_home) => self.home.as_ref()?.join(in_home),
            None => PathBuf::from(path),
        };
        path.is_absolute().then_some(path)
    }

    /// The last choices, if they can be read.
    pub fn last_choice(&self) -> Option<Choice> {
        let text = kept_file::read(&self.choice_file(), MAX_LEN).ok()??;
        let kept: Kept = serde_json::from_str(&text).ok()?;
        Some(Choice {
            mode: Mode::from_option(&kept.mode).filter(|_| kept.version == VERSION)?,
            sound: kept.sound,
        })
    }

    pub fn keep(&self, choice: Choice) -> io::Result<()> {
        let kept = Kept {
            version: VERSION,
            mode: choice.mode.option().to_owned(),
            sound: choice.sound,
        };
        let text = serde_json::to_string_pretty(&kept).expect("a name and a boolean") + "\n";
        kept_file::replace(&self.choice_file(), &text)
    }

    fn choice_file(&self) -> PathBuf {
        self.folder.join(CHOICE_FILE)
    }

    #[cfg(test)]
    pub fn at(folder: &std::path::Path) -> Self {
        Self {
            folder: folder.to_owned(),
            home: Some(folder.to_owned()),
            built_in: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Kept {
    version: u32,
    mode: String,
    sound: bool,
}

/// Errors say the line, and not what is in it.
fn parse(text: &str) -> Result<Lines, String> {
    let mut lines = Lines::default();
    for (number, line) in (1..).zip(text.trim_start_matches('\u{feff}').lines()) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("line {number} is not `name = value`"))?;
        let value = value.trim();
        let value = ['"', '\'']
            .iter()
            .find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote))
            .unwrap_or(value);
        if value.is_empty() {
            return Err(format!("line {number} has no value"));
        }
        let twice = || format!("line {number} repeats one before it");
        match key.trim() {
            "server" if lines.server.is_some() => return Err(twice()),
            "server" => lines.server = Some(value.to_owned()),
            "secret_file" if lines.secret_file.is_some() => return Err(twice()),
            "secret_file" => lines.secret_file = Some(value.to_owned()),
            "test_video" => lines.test_video = value == "yes",
            _ => {
                return Err(format!(
                    "line {number} has another name than `server` and `secret_file`"
                ));
            }
        }
    }
    Ok(lines)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    const SECRET: &str = "a-SECRET-of-this-test-0123456789-abcdef";

    /// A new folder, removed with it.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new() -> Self {
            let name = format!("settings-test-{:016x}", rand::random::<u64>());
            let path = env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub fn write(&self, name: &str, text: &str) {
            fs::write(self.0.join(name), text).unwrap();
            fs::set_permissions(self.0.join(name), fs::Permissions::from_mode(0o600)).unwrap();
        }

        /// Settings that are right, for the server at `address`.
        pub fn right(&self, address: &str) {
            self.write("the secret", &format!("{SECRET}\n"));
            let text = format!("server = {address}\nsecret_file = ~/the secret\n");
            self.write(SERVER_FILE, &text);
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_what_the_files_say_is_read_every_time() {
        let folder = Folder::new();
        let settings = Settings::at(&folder.0);
        assert_eq!(settings.find().unwrap_err().kind, Kind::SettingsMissing);
        folder.right("https://stream.example");
        let (server, secret) = settings.find().unwrap();
        assert_eq!(server.rooms_url(), "https://stream.example/rooms");
        assert_eq!(secret.unwrap().expose(), SECRET);
        assert!(!settings.test_video());
        // A link to a file kept elsewhere is as good
        let name = folder.0.join(SERVER_FILE);
        fs::rename(&name, folder.0.join("mine")).unwrap();
        symlink(folder.0.join("mine"), &name).unwrap();
        assert!(settings.find().is_ok());
        fs::remove_file(folder.0.join("the secret")).unwrap();
        assert_eq!(settings.find().unwrap_err().kind, Kind::SecretWrong);
    }

    #[test]
    fn test_a_wrong_file_is_told_without_what_is_in_it() {
        let folder = Folder::new();
        let settings = Settings::at(&folder.0);
        folder.write("empty", "");
        folder.write("open", SECRET);
        let open = folder.0.join("open");
        fs::set_permissions(&open, fs::Permissions::from_mode(0o644)).unwrap();
        let good = "server = https://stream.example\n";
        for (text, kind) in [
            (String::new(), Kind::SettingsWrong),
            (SECRET.to_owned(), Kind::SettingsWrong),
            (format!("{SECRET} = 1"), Kind::SettingsWrong),
            (format!("server = {SECRET}/x"), Kind::SettingsWrong),
            (format!("server = http://{SECRET}"), Kind::SettingsWrong),
            // The secret in the place of its file
            (format!("{good}secret_file = {SECRET}"), Kind::SettingsWrong),
            (format!("{good}{good}"), Kind::SettingsWrong),
            (format!("{good}secret_file ="), Kind::SettingsWrong),
            (format!("{good}secret_file = ~/none"), Kind::SecretWrong),
            (format!("{good}secret_file = ~/empty"), Kind::SecretWrong),
            (format!("{good}secret_file = ~/open"), Kind::SecretWrong),
        ] {
            folder.write(SERVER_FILE, &text);
            let trouble = settings.find().expect_err(&text);
            assert_eq!(trouble.kind, kind, "{text}: {trouble}");
            assert!(!trouble.detail.contains(SECRET), "{trouble}");
        }
    }

    #[test]
    fn test_the_server_it_was_compiled_for_gives_way_to_the_files() {
        let folder = Folder::new();
        let mut settings = Settings::at(&folder.0);
        settings.built_in = Some("https://built.example");
        let found = |text: &str| {
            folder.write(SERVER_FILE, text);
            let found = settings.find().map_err(|trouble| trouble.kind);
            found.map(|(server, secret)| (server.authority, secret.is_some()))
        };
        let built_in = |secret| Ok(("built.example".to_owned(), secret));
        let mine = |secret| Ok(("mine.example".to_owned(), secret));
        assert_eq!(found("# nothing"), built_in(false));
        folder.right("https://mine.example");
        let both = fs::read_to_string(folder.0.join(SERVER_FILE)).unwrap();
        assert_eq!(found(&both), mine(true));
        assert_eq!(found("server = https://mine.example"), mine(false));
        assert_eq!(found("secret_file = ~/the secret"), built_in(true));
        // Never the other in the place of one that is wrong
        assert_eq!(found("server = mine"), Err(Kind::SettingsWrong));
        assert_eq!(found("nonsense"), Err(Kind::SettingsWrong));
        fs::remove_file(folder.0.join(SERVER_FILE)).unwrap();
        let (server, secret) = settings.find().unwrap();
        assert_eq!(server.host(), "built.example");
        assert!(secret.is_none());
    }

    #[test]
    fn test_the_way_it_is_written_matters_little() {
        let text = "\u{feff}# mine\r\n\r\n server=\"https://a.example\"\r\nsecret_file = '/a b'\n\
                    test_video = yes";
        let lines = Lines {
            server: Some("https://a.example".to_owned()),
            secret_file: Some("/a b".to_owned()),
            test_video: true,
        };
        assert_eq!(parse(text), Ok(lines));
    }

    #[test]
    fn test_the_last_choice_is_kept() {
        let folder = Folder::new();
        let settings = Settings::at(&folder.0.join("new"));
        assert_eq!(settings.last_choice(), None);
        for (mode, sound) in [(Mode::Game, false), (Mode::Watch, true)] {
            settings.keep(Choice { mode, sound }).unwrap();
            assert_eq!(settings.last_choice(), Some(Choice { mode, sound }));
        }
        let settings = Settings::at(&folder.0);
        for wrong in ["", "{", r#"{"version":2,"mode":"game","sound":true}"#] {
            folder.write(CHOICE_FILE, wrong);
            assert_eq!(settings.last_choice(), None, "{wrong}");
        }
    }

    #[test]
    fn test_where_it_is() {
        let folder = |config: Option<&str>, home: Option<&str>| {
            folder_in(config.map(OsStr::new), home.map(OsStr::new))
        };
        let in_home = Some(PathBuf::from("/home/a/.config/screensharing"));
        assert_eq!(folder(None, Some("/home/a")), in_home);
        assert_eq!(folder(Some("relative"), Some("/home/a")), in_home);
        let elsewhere = Some(PathBuf::from("/c/screensharing"));
        assert_eq!(folder(Some("/c"), Some("/home/a")), elsewhere);
        assert_eq!(folder(None, None), None);
    }
}
