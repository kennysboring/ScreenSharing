//! The room secret: the server only creates rooms (POST /rooms) for a client that sends it as
//! `Authorization: Bearer <secret>`.
//!
//! Read from the environment, never from the command line (which `ps` shows to every user):
//! either the value itself in [`ROOM_SECRET_ENV`], or the path of a file holding it in
//! [`ROOM_SECRET_FILE_ENV`]. The file must be a regular file (not a symlink) owned by the user,
//! with no permission for group or others (0600 or 0400). There is no default: without a
//! secret the server refuses to start, and the streamer only gets a room from a server in the
//! open mode.
//!
//! Under systemd, a secret given with LoadCredential= sits in the service's credentials
//! directory ([`CREDENTIALS_DIRECTORY_ENV`]): read-only, readable only by the service's user and
//! root, but its files may belong to root with an ACL for the user. For a file directly in that
//! directory (its parent, resolved, is the directory) the owner and permission checks are
//! skipped. The file is then opened relative to the opened directory (openat) without
//! following a symlink, so what is read is an entry of that directory and nothing else. Every
//! other path keeps the strict rules.

use std::{
    ffi::{CString, OsStr},
    fmt,
    fs::File,
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawFd, FromRawFd},
    },
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;

/// Set by systemd for a service with credentials: the directory holding them.
pub const CREDENTIALS_DIRECTORY_ENV: &str = "CREDENTIALS_DIRECTORY";

/// Environment variable holding the secret itself.
pub const ROOM_SECRET_ENV: &str = "SCREENSHARING_ROOM_SECRET";
/// Environment variable holding the path of a file with the secret.
pub const ROOM_SECRET_FILE_ENV: &str = "SCREENSHARING_ROOM_SECRET_FILE";
/// Shortest secret accepted, in characters (for example `openssl rand -base64 32` gives 44).
pub const MIN_SECRET_LEN: usize = 32;
/// Largest secret file read.
const MAX_FILE_LEN: u64 = 4096;

/// A secret. Debug shows `<redacted>`; there is no Display.
#[derive(Clone)]
pub struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl Secret {
    /// At least [`MIN_SECRET_LEN`] visible ASCII characters (it travels in an HTTP header).
    pub fn new(value: String) -> Result<Self, String> {
        if value.len() < MIN_SECRET_LEN {
            return Err(format!(
                "the secret must be at least {MIN_SECRET_LEN} characters"
            ));
        }
        if !value.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("the secret must be visible ASCII characters, with no spaces".to_owned());
        }
        Ok(Self(value))
    }

    /// The value, to send it. Never print it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether `candidate` is the secret, in time that does not depend on where they differ
    /// (only on the lengths).
    pub fn matches(&self, candidate: &str) -> bool {
        ct_eq(self.0.as_bytes(), candidate.as_bytes())
    }
}

/// Whether `a` and `b` are equal, in time that does not depend on where they differ (only on
/// the lengths). For comparing tokens.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

/// The secret from the process environment (see the module docs).
pub fn from_env() -> Result<Secret, String> {
    load(
        std::env::var_os(ROOM_SECRET_ENV).as_deref(),
        std::env::var_os(ROOM_SECRET_FILE_ENV).as_deref(),
        std::env::var_os(CREDENTIALS_DIRECTORY_ENV).as_deref(),
    )
}

/// The same, or `None` if neither variable is set.
pub fn from_env_if_any() -> Result<Option<Secret>, String> {
    let set = |name| std::env::var_os(name).is_some();
    let any = set(ROOM_SECRET_ENV) || set(ROOM_SECRET_FILE_ENV);
    any.then(from_env).transpose()
}

/// The room secret from the two variables' values: exactly one must be set. `credentials`:
/// the value of [`CREDENTIALS_DIRECTORY_ENV`], if any.
pub fn load(
    value: Option<&OsStr>,
    file: Option<&OsStr>,
    credentials: Option<&OsStr>,
) -> Result<Secret, String> {
    load_named(
        value,
        file,
        ROOM_SECRET_ENV,
        ROOM_SECRET_FILE_ENV,
        credentials,
    )
}

/// A secret from the values of the variables named `value_env` (the secret) and `file_env` (a
/// file holding it, with the same rules as the room secret's): exactly one must be set.
pub fn load_named(
    value: Option<&OsStr>,
    file: Option<&OsStr>,
    value_env: &str,
    file_env: &str,
    credentials: Option<&OsStr>,
) -> Result<Secret, String> {
    match (value, file) {
        (Some(_), Some(_)) => Err(format!("set only one of {value_env} and {file_env}")),
        (None, None) => Err(format!(
            "no secret: set {value_env}, or {file_env} to a file with permissions 0600"
        )),
        (Some(value), None) => {
            let value = value
                .to_str()
                .ok_or_else(|| format!("{value_env} is not valid UTF-8"))?;
            Secret::new(value.to_owned())
        }
        (None, Some(path)) => Secret::new(read_secret_file(
            Path::new(path),
            credentials.map(Path::new),
        )?),
    }
}

/// When `path` names a file directly in the systemd credentials directory `credentials`: that
/// directory, resolved, and the file's name.
fn in_credentials_dir<'a>(
    path: &'a Path,
    credentials: Option<&Path>,
) -> Option<(PathBuf, &'a OsStr)> {
    let credentials = credentials?.canonicalize().ok()?;
    let name = path.file_name()?;
    let parent = path.parent()?.canonicalize().ok()?;
    (parent == credentials).then_some((credentials, name))
}

/// Opens `name` inside the directory `dir` without following a symlink at either step.
fn open_in_dir(dir: &Path, name: &OsStr) -> io::Result<File> {
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    let name = CString::new(name.as_bytes()).map_err(io::Error::other)?;
    // SAFETY: dir is an open directory, name a NUL-terminated string that lives across the call
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new file descriptor that nothing else owns
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Reads a secret file: no symlink, a regular file owned by this user, no permission for group
/// or others (except in the systemd credentials directory, see the module docs). One trailing
/// newline is removed.
fn read_secret_file(path: &Path, credentials: Option<&Path>) -> Result<String, String> {
    let shown = path.display();
    let in_credentials = in_credentials_dir(path, credentials);
    let from_systemd = in_credentials.is_some();
    let opened = match &in_credentials {
        Some((dir, name)) => open_in_dir(dir, name),
        None => File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path),
    };
    let mut file = opened.map_err(|e| format!("room secret file {shown}: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("room secret file {shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("room secret file {shown} is not a regular file"));
    }
    // SAFETY: geteuid has no preconditions and cannot fail
    if !from_systemd && meta.uid() != unsafe { libc::geteuid() } {
        return Err(format!(
            "room secret file {shown} is not owned by this user"
        ));
    }
    if !from_systemd && meta.mode() & 0o077 != 0 {
        return Err(format!(
            "room secret file {shown} can be read by others (permissions {:o}): use chmod 600",
            meta.mode() & 0o777
        ));
    }
    if meta.len() > MAX_FILE_LEN {
        return Err(format!("room secret file {shown} is too large"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| format!("room secret file {shown}: {e}"))?;
    let text = text
        .strip_suffix('\n')
        .map(|t| t.strip_suffix('\r').unwrap_or(t))
        .unwrap_or(&text);
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
    };

    const GOOD: &str = "0123456789abcdefghijklmnopqrstuvwxyz-_=+/";

    /// A new empty directory for one test.
    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("common-secret-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str, mode: u32) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn test_secret_rules() {
        assert!(Secret::new(GOOD.to_owned()).is_ok());
        assert!(Secret::new("short".to_owned()).is_err());
        assert!(Secret::new(format!("{GOOD} with spaces")).is_err());
        assert!(Secret::new(format!("{GOOD}\u{e9}")).is_err());
    }

    #[test]
    fn test_debug_and_errors_never_show_the_value() {
        let secret = Secret::new(GOOD.to_owned()).unwrap();
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        let short = "a-short-secret-value";
        let e = load(Some(OsStr::new(short)), None, None).unwrap_err();
        assert!(!e.contains(short), "{e}");
    }

    #[test]
    fn test_matches() {
        let secret = Secret::new(GOOD.to_owned()).unwrap();
        assert!(secret.matches(GOOD));
        assert!(!secret.matches(&GOOD[1..]));
        assert!(!secret.matches(&format!("{GOOD}x")));
        assert!(!secret.matches(&GOOD.replace('0', "1")));
        assert!(!secret.matches(""));
    }

    #[test]
    fn test_ct_eq() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn test_load_needs_exactly_one_source() {
        assert!(load(None, None, None).is_err());
        assert!(
            load(
                Some(OsStr::new(GOOD)),
                Some(OsStr::new("/nonexistent")),
                None
            )
            .is_err()
        );
        assert_eq!(
            load(Some(OsStr::new(GOOD)), None, None).unwrap().expose(),
            GOOD
        );
    }

    #[test]
    fn test_load_from_a_private_file() {
        let dir = temp_dir("private");
        let path = dir.join("secret");
        write(&path, &format!("{GOOD}\n"), 0o600);
        assert_eq!(
            load(None, Some(path.as_os_str()), None).unwrap().expose(),
            GOOD,
            "the trailing newline is dropped"
        );
        write(&path, &format!("{GOOD}\r\n"), 0o400);
        assert_eq!(
            load(None, Some(path.as_os_str()), None).unwrap().expose(),
            GOOD
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_systemd_credentials_skip_the_owner_and_mode_checks_only_there() {
        let creds = temp_dir("credentials");
        let path = creds.join("room-secret");
        // Readable by group, as with systemd's ACL for the service user
        write(&path, GOOD, 0o440);
        let c = Some(creds.as_os_str());
        assert_eq!(
            load(None, Some(path.as_os_str()), c).unwrap().expose(),
            GOOD
        );
        // The same file outside the credentials directory is refused
        assert!(load(None, Some(path.as_os_str()), None).is_err());
        let other = temp_dir("not-credentials");
        assert!(
            load(None, Some(path.as_os_str()), Some(other.as_os_str())).is_err(),
            "another directory is not the credentials one"
        );
        // A symlink in the credentials directory is still refused
        let link = creds.join("link");
        symlink(&path, &link).unwrap();
        assert!(load(None, Some(link.as_os_str()), c).is_err());
        fs::remove_dir_all(creds).unwrap();
        fs::remove_dir_all(other).unwrap();
    }

    #[test]
    fn test_the_credentials_exception_never_reaches_outside_the_directory() {
        let creds = temp_dir("credentials-paths");
        let outside = temp_dir("credentials-outside");
        let c = Some(creds.as_os_str());

        // A group-readable file outside, reached through a symlink in the credentials directory
        let target = outside.join("secret");
        write(&target, GOOD, 0o440);
        let link = creds.join("points-outside");
        symlink(&target, &link).unwrap();
        assert!(
            load(None, Some(link.as_os_str()), c).is_err(),
            "symlink to outside"
        );

        // A subdirectory of the credentials directory gets the strict rules
        fs::create_dir(creds.join("sub")).unwrap();
        let nested = creds.join("sub").join("secret");
        write(&nested, GOOD, 0o440);
        assert!(
            load(None, Some(nested.as_os_str()), c).is_err(),
            "subdirectory"
        );

        // A symlinked subdirectory that leads outside: its parent resolves outside, strict rules
        symlink(&outside, creds.join("out")).unwrap();
        let through = creds.join("out").join("secret");
        assert!(
            load(None, Some(through.as_os_str()), c).is_err(),
            "dir symlink"
        );

        // Paths that resolve to a file really inside are accepted: `..` and a symlinked parent
        let inside = creds.join("room-secret");
        write(&inside, GOOD, 0o440);
        let dotted = creds.join("sub").join("..").join("room-secret");
        assert_eq!(
            load(None, Some(dotted.as_os_str()), c).unwrap().expose(),
            GOOD
        );
        let alias = outside.join("creds-alias");
        symlink(&creds, &alias).unwrap();
        let via_alias = alias.join("room-secret");
        assert_eq!(
            load(None, Some(via_alias.as_os_str()), c).unwrap().expose(),
            GOOD
        );
        // CREDENTIALS_DIRECTORY given through a symlink is resolved too
        assert_eq!(
            load(None, Some(inside.as_os_str()), Some(alias.as_os_str()))
                .unwrap()
                .expose(),
            GOOD
        );
        // Strict rules for the same group-readable file with no credentials directory
        let e = load(None, Some(inside.as_os_str()), None).unwrap_err();
        assert!(e.contains("chmod 600"), "{e}");

        fs::remove_dir_all(creds).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn test_load_refuses_a_file_others_can_read_a_symlink_or_a_directory() {
        let dir = temp_dir("refused");
        let path = dir.join("secret");
        for mode in [0o644, 0o640, 0o604, 0o660] {
            write(&path, GOOD, mode);
            let e = load(None, Some(path.as_os_str()), None).unwrap_err();
            assert!(e.contains("chmod 600"), "{mode:o}: {e}");
            assert!(!e.contains(GOOD));
        }
        write(&path, GOOD, 0o600);
        let link = dir.join("link");
        symlink(&path, &link).unwrap();
        assert!(load(None, Some(link.as_os_str()), None).is_err(), "symlink");
        assert!(
            load(None, Some(dir.as_os_str()), None).is_err(),
            "directory"
        );
        assert!(load(None, Some(dir.join("missing").as_os_str()), None).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
