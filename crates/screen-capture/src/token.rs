//! The ScreenCast portal's restore token: with it, the next run reuses the screen the user
//! chose without showing the dialog again. It grants access to the screen, so it is a secret:
//! stored only for this user (0600 file in a 0700 directory), replaced atomically, never printed
//! or logged ([`RestoreToken`] has no `Display` and a redacted `Debug`).

use std::{
    ffi::OsStr,
    fmt,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const APP_DIR: &str = "screen-sharing";
pub const FILE_NAME: &str = "portal-restore-token";
const MAX_TOKEN_LEN: usize = 512;
const FILE_MODE: u32 = 0o600;
const DIR_MODE: u32 = 0o700;

/// A restore token as the portal returned it.
#[derive(Clone, PartialEq, Eq)]
pub struct RestoreToken(String);

impl RestoreToken {
    /// `None` unless it is 1 to 512 bytes of visible ASCII (no spaces or control characters):
    /// the portal hands out UUIDs, and anything else is not stored or sent back.
    pub fn new(token: String) -> Option<Self> {
        let valid = (1..=MAX_TOKEN_LEN).contains(&token.len())
            && token.bytes().all(|b| b.is_ascii_graphic());
        valid.then_some(Self(token))
    }

    /// For the portal call only.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RestoreToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RestoreToken(<redacted>)")
    }
}

/// Where the token lives: `$XDG_STATE_HOME/screen-sharing/portal-restore-token`, with
/// `$HOME/.local/state` when XDG_STATE_HOME is unset, empty or relative (the XDG spec says to
/// ignore relative paths). `None` without a usable HOME either.
pub fn token_path(xdg_state_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    fn absolute(dir: Option<&OsStr>) -> Option<&Path> {
        dir.map(Path::new).filter(|p| p.is_absolute())
    }
    let state = absolute(xdg_state_home)
        .map(Path::to_path_buf)
        .or_else(|| absolute(home).map(|h| h.join(".local/state")))?;
    Some(state.join(APP_DIR).join(FILE_NAME))
}

/// Loads, saves and forgets the token file.
pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    /// The store at [`token_path`] for this process's environment.
    pub fn from_env() -> io::Result<Self> {
        token_path(
            std::env::var_os("XDG_STATE_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .map(Self::at)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "neither XDG_STATE_HOME nor HOME is an absolute path",
            )
        })
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored token; `None` if there is none. A file with any group or other permission
    /// is not trusted: it is deleted and treated as no token, so the portal asks again and a
    /// fresh token is saved with 0600. A symlink, a non-regular file or malformed content is an
    /// error (whose message never includes the content).
    pub fn load(&self) -> io::Result<Option<RestoreToken>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the restore token path is not a regular file",
            ));
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            drop(file);
            fs::remove_file(&self.path)?;
            eprintln!(
                "screen-capture: the restore token file was accessible to other users; deleted \
                 it, the portal will ask for the screen again"
            );
            return Ok(None);
        }
        let mut bytes = Vec::new();
        file.take(MAX_TOKEN_LEN as u64 + 1)
            .read_to_end(&mut bytes)?;
        String::from_utf8(bytes)
            .ok()
            .and_then(RestoreToken::new)
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the stored restore token is malformed",
                )
            })
    }

    /// Replaces the stored token atomically: a temporary file in the same directory, synced,
    /// then renamed over the old one, so a crash leaves either the old token or the new one.
    pub fn save(&self, token: &RestoreToken) -> io::Result<()> {
        let dir = self.path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "token path has no directory")
        })?;
        DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(dir)?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let temp = dir.join(format!(".{FILE_NAME}.{}.{nanos}.tmp", std::process::id()));

        let write = || -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(FILE_MODE)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temp)?;
            file.write_all(token.as_str().as_bytes())?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        // The rename is only durable once the directory entry is
        File::open(dir)?.sync_all()
    }

    /// Deletes the stored token (`--forget-screen`); not having one is fine.
    pub fn forget(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const TOKEN: &str = "3f2b8c1e-9a47-4d1b-8e2f-6c5a0b9d7e41";

    /// A fresh directory under the system temp dir, removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "screen-capture-token-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        /// A store whose state directory does not exist yet.
        fn store(&self) -> TokenStore {
            TokenStore::at(self.0.join("state").join(APP_DIR).join(FILE_NAME))
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn token() -> RestoreToken {
        RestoreToken::new(TOKEN.to_owned()).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn test_token_path() {
        let os = |s: &'static str| Some(OsStr::new(s));
        assert_eq!(
            token_path(os("/state"), os("/home/u")),
            Some(PathBuf::from("/state/screen-sharing/portal-restore-token"))
        );
        let fallback = Some(PathBuf::from(
            "/home/u/.local/state/screen-sharing/portal-restore-token",
        ));
        assert_eq!(token_path(None, os("/home/u")), fallback);
        assert_eq!(token_path(os(""), os("/home/u")), fallback, "empty");
        assert_eq!(token_path(os("state"), os("/home/u")), fallback, "relative");
        assert_eq!(token_path(None, os("home")), None);
        assert_eq!(token_path(None, None), None);
    }

    #[test]
    fn test_token_validation() {
        assert!(RestoreToken::new(TOKEN.to_owned()).is_some());
        assert!(RestoreToken::new("x".repeat(MAX_TOKEN_LEN)).is_some());
        for bad in [
            String::new(),
            "x".repeat(MAX_TOKEN_LEN + 1),
            format!("{TOKEN}\n"),
            "two words".to_owned(),
            "tab\there".to_owned(),
            "não-ascii".to_owned(),
        ] {
            assert!(RestoreToken::new(bad.clone()).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn test_debug_never_shows_the_token() {
        let shown = format!("{:?} {:#?}", token(), Some(token()));
        assert!(!shown.contains(TOKEN), "{shown}");
        assert!(shown.contains("redacted"));
    }

    #[test]
    fn test_save_and_load_round_trip_with_private_permissions() {
        let dir = TestDir::new();
        let store = dir.store();
        assert_eq!(store.load().unwrap(), None, "nothing stored yet");

        store.save(&token()).unwrap();
        assert_eq!(store.load().unwrap(), Some(token()));
        assert_eq!(mode(store.path()), 0o600);
        assert_eq!(mode(store.path().parent().unwrap()), 0o700);
        assert_eq!(
            fs::read(store.path()).unwrap(),
            TOKEN.as_bytes(),
            "no newline"
        );
    }

    #[test]
    fn test_save_replaces_the_old_token_and_leaves_no_temp_file() {
        let dir = TestDir::new();
        let store = dir.store();
        store.save(&token()).unwrap();
        // The old file was readable by others: the replacement must not inherit that
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
        let newer = RestoreToken::new("second-token".to_owned()).unwrap();
        store.save(&newer).unwrap();

        assert_eq!(store.load().unwrap(), Some(newer));
        assert_eq!(mode(store.path()), 0o600);
        let names: Vec<_> = fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [FILE_NAME]);
    }

    #[test]
    fn test_token_accessible_to_others_is_deleted_and_not_used() {
        let dir = TestDir::new();
        let store = dir.store();
        // Readable by everyone, and by the group only: neither is trusted
        for open in [0o644, 0o640, 0o602] {
            store.save(&token()).unwrap();
            fs::set_permissions(store.path(), fs::Permissions::from_mode(open)).unwrap();

            assert_eq!(store.load().unwrap(), None, "mode {open:o}");
            assert!(!store.path().exists(), "mode {open:o}: file deleted");
        }
        // The next save (after the portal dialog) is private again
        store.save(&token()).unwrap();
        assert_eq!(store.load().unwrap(), Some(token()));
        assert_eq!(mode(store.path()), 0o600);
    }

    #[test]
    fn test_malformed_token_is_an_error_without_its_content() {
        let dir = TestDir::new();
        let store = dir.store();
        store.save(&token()).unwrap();
        let secret = format!("{TOKEN} plus junk");
        fs::write(store.path(), &secret).unwrap();

        let err = store.load().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!err.to_string().contains(TOKEN), "{err}");

        fs::write(store.path(), "x".repeat(10_000)).unwrap();
        assert_eq!(store.load().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_load_refuses_a_symlink() {
        let dir = TestDir::new();
        let store = dir.store();
        let elsewhere = dir.0.join("elsewhere");
        fs::write(&elsewhere, TOKEN).unwrap();
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, store.path()).unwrap();

        assert!(store.load().is_err());
    }

    #[test]
    fn test_load_refuses_a_directory() {
        let dir = TestDir::new();
        let store = dir.store();
        fs::create_dir_all(store.path()).unwrap();
        assert_eq!(store.load().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_forget() {
        let dir = TestDir::new();
        let store = dir.store();
        store.forget().unwrap();
        store.save(&token()).unwrap();
        store.forget().unwrap();
        assert_eq!(store.load().unwrap(), None);
    }
}
