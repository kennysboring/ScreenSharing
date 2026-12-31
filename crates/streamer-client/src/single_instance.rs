//! One copy of the program per user, however it was opened: two would mean two encoders on the
//! GPU, which has hung this PC before.
//!
//! What says that a copy runs is a lock the kernel keeps on an open file (`flock`), and nothing
//! that is written: a copy that crashed or was killed leaves no lock, and no number has to be
//! believed. The kernel lets go of it when the last thread of the process is gone, so a copy whose
//! encoder hangs inside the driver still counts, even after its end was asked for.
//!
//! The file is in the home folder the system has for the user. `HOME` and the `XDG_*` folders can
//! differ between a terminal and a desktop's icon, and each would then have a lock of its own.

use std::{
    ffi::{CStr, OsStr},
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const FILE: &str = ".local/state/screen-sharing/running";
/// The longest port, and some.
const MAX_LEN: u64 = 16;

/// Why this copy may not run.
#[derive(Debug, PartialEq)]
pub enum Refused {
    /// Another one does. The port of its panel, once it has one
    Running(Option<u16>),
    /// It cannot be told
    Unknown(String),
}

/// The lock. It ends with this, or with the process after [`Self::hold_until_exit`].
#[derive(Debug)]
pub struct Instance(File);

/// The home folder of the user that runs this, from the system's list of users.
fn home() -> Option<PathBuf> {
    let mut buffer = vec![0; 16 * 1024];
    // SAFETY: an all-zero passwd is valid: numbers and null pointers
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: the pointers are to live values, and the length is the buffer's
    let error = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if error != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: the call succeeded: a string that ends, in the buffer, which is still there
    let home = unsafe { CStr::from_ptr(entry.pw_dir) };
    let home = PathBuf::from(OsStr::from_bytes(home.to_bytes()));
    home.is_absolute().then_some(home)
}

/// Takes the lock of this user, if no other copy has it.
pub fn take() -> Result<Instance, Refused> {
    let home = home().ok_or_else(|| {
        Refused::Unknown("the system has no home folder for this user".to_owned())
    })?;
    take_at(&home.join(FILE))
}

/// The folder of the lock, which is there once it was taken: the log goes in it too.
pub fn folder() -> Option<PathBuf> {
    home()?.join(FILE).parent().map(Path::to_owned)
}

fn take_at(path: &Path) -> Result<Instance, Refused> {
    let failed = |e: io::Error| Refused::Unknown(format!("{}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir).map_err(failed)?;
    }
    loop {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(failed)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Refused::Running(port_in(&mut file))),
            Err(TryLockError::Error(e)) => return Err(failed(e)),
        }
        // Someone may have replaced the file meanwhile: another copy would lock the new one
        let locked = file.metadata().map_err(failed)?;
        let same = |there: fs::Metadata| (there.dev(), there.ino()) == (locked.dev(), locked.ino());
        if fs::symlink_metadata(path).is_ok_and(same) {
            // What the last copy wrote says nothing any more
            file.set_len(0).map_err(failed)?;
            return Ok(Instance(file));
        }
    }
}

fn port_in(file: &mut File) -> Option<u16> {
    let mut text = String::new();
    file.take(MAX_LEN).read_to_string(&mut text).ok()?;
    text.strip_suffix('\n')?.parse().ok()
}

impl Instance {
    /// Leaves word of where the panel is, for a copy that finds this one running.
    pub fn set_panel(&mut self, port: u16) -> io::Result<()> {
        self.0.set_len(0)?;
        self.0.rewind()?;
        self.0.write_all(format!("{port}\n").as_bytes())
    }

    /// Never closes the file: the kernel does, once every thread of this process is gone.
    pub fn hold_until_exit(self) {
        std::mem::forget(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let name = format!("instance-test-{:016x}", rand::random::<u64>());
            Self(std::env::temp_dir().join(name))
        }

        fn file(&self) -> PathBuf {
            self.0.join("state/app/running")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_only_one_at_a_time_and_the_other_is_told_where_the_panel_is() {
        let folder = Folder::new();
        let path = folder.file();
        let mut first = take_at(&path).unwrap();
        assert_eq!(take_at(&path).unwrap_err(), Refused::Running(None));
        first.set_panel(8787).unwrap();
        first.set_panel(99).unwrap();
        // Asking changes nothing
        for _ in 0..2 {
            assert_eq!(take_at(&path).unwrap_err(), Refused::Running(Some(99)));
        }
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        drop(first);
        // What it wrote is still there, and does not count
        assert_eq!(fs::read_to_string(&path).unwrap(), "99\n");
        let second = take_at(&path).unwrap();
        assert_eq!(take_at(&path).unwrap_err(), Refused::Running(None));
        second.hold_until_exit();
        assert_eq!(take_at(&path).unwrap_err(), Refused::Running(None));
    }

    #[test]
    fn test_what_is_written_is_only_ever_a_port() {
        let folder = Folder::new();
        let path = folder.file();
        let _running = take_at(&path).unwrap();
        for text in [
            "",
            "8787",
            "99999\n",
            "x\n",
            "-1\n",
            "8787\n8788\n",
            "8787\n            99",
        ] {
            fs::write(&path, text).unwrap();
            assert_eq!(
                take_at(&path).unwrap_err(),
                Refused::Running(None),
                "{text:?}"
            );
        }
    }

    #[test]
    fn test_without_a_file_to_lock_it_does_not_run() {
        let folder = Folder::new();
        let path = folder.file();
        fs::create_dir_all(&path).unwrap();
        assert!(matches!(take_at(&path), Err(Refused::Unknown(_))));
        fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &path).unwrap();
        assert!(matches!(take_at(&path), Err(Refused::Unknown(_))));
        let below_a_file = Path::new("/dev/null/running");
        assert!(matches!(take_at(below_a_file), Err(Refused::Unknown(_))));
    }

    #[test]
    fn test_the_home_folder_is_the_systems_whatever_the_environment_says() {
        let home = home().expect("this user has one");
        assert!(home.is_absolute());
        let helper = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("single_instance::tests::prints_the_home_folder")
            .env("HOME", "/elsewhere")
            .env("XDG_STATE_HOME", "/elsewhere")
            .output()
            .unwrap();
        let text = String::from_utf8(helper.stdout).unwrap();
        assert!(
            text.contains(&format!("home={}\n", home.display())),
            "{text}"
        );
    }

    #[test]
    #[ignore = "run by the test above, with another environment"]
    fn prints_the_home_folder() {
        println!("\nhome={}", home().unwrap().display());
    }
}
