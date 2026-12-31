//! Everything the program prints, in a file, when it was opened by its icon and there is no
//! terminal: `~/.local/state/screen-sharing/log.txt`, and the one before it in `log.old.txt`. Both
//! together have a limit, only the user can read them, and [`crate::hidden`] takes out what tells
//! who is where: the links, the addresses, the keys, and the server's name.
//!
//! The output goes into a pipe, and a thread writes it down: whatever prints does not know.

use crate::hidden;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

const FILE: &str = "log.txt";
const OLD_FILE: &str = "log.old.txt";
/// Of each of the two: some hours of transmission.
const MAX_LEN: u64 = 5 * 1024 * 1024;
/// A longer line is cut.
const MAX_LINE: u64 = 4096;
/// For the last lines to be written.
const END_LIMIT: Duration = Duration::from_secs(1);

/// What is never written, besides what [`hidden`] finds by itself.
#[derive(Clone, Default)]
pub struct Known(Arc<Mutex<Vec<String>>>);

impl Known {
    pub fn add(&self, text: &str) {
        let mut known = self.0.lock().unwrap();
        if !known.iter().any(|there| there == text) {
            known.push(text.to_owned());
        }
    }

    fn hide(&self, line: &str) -> String {
        let known = self.0.lock().unwrap();
        let known: Vec<&str> = known.iter().map(String::as_str).collect();
        hidden::hide(line, &known)
    }
}

struct Files {
    folder: PathBuf,
    file: File,
    len: u64,
    max: u64,
}

fn open(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("the log is not a regular file"));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

impl Files {
    fn new(folder: &Path, max: u64) -> io::Result<Self> {
        let file = open(&folder.join(FILE))?;
        Ok(Self {
            len: file.metadata()?.len(),
            folder: folder.to_owned(),
            file,
            max,
        })
    }

    fn write(&mut self, line: &str) -> io::Result<()> {
        if self.len + line.len() as u64 > self.max {
            let path = self.folder.join(FILE);
            fs::rename(&path, self.folder.join(OLD_FILE))?;
            self.file = open(&path)?;
            self.len = 0;
        }
        self.file.write_all(line.as_bytes())?;
        self.len += line.len() as u64;
        Ok(())
    }
}

/// The date and the time here, for each line.
fn now() -> String {
    // SAFETY: time writes nothing with a null pointer, and an all-zero tm is valid (its zone's name
    // is a pointer that nothing here reads)
    let (seconds, mut at) = unsafe { (libc::time(std::ptr::null_mut()), std::mem::zeroed()) };
    // SAFETY: both pointers are to live values
    let known = unsafe { !libc::localtime_r(&seconds, &mut at).is_null() };
    if !known {
        return seconds.to_string();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        at.tm_year + 1900,
        at.tm_mon + 1,
        at.tm_mday,
        at.tm_hour,
        at.tm_min,
        at.tm_sec
    )
}

/// Writes down what comes, until it ends.
fn write_down(from: impl Read, mut files: Files, known: &Known) {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    let mut goes_on = false;
    loop {
        line.clear();
        match from.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
        let rest = goes_on;
        goes_on = line.len() as u64 == MAX_LINE && !line.ends_with(b"\n");
        // Of a line that was cut: half a key would not look like one
        if rest {
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        // The end of what was cut may be half a key too
        let text = match text.rsplit_once(' ') {
            Some((whole, _)) if goes_on => whole,
            _ => text,
        };
        // A disk that is full loses lines, and the program goes on
        let _ = files.write(&format!("{} {}\n", now(), known.hide(text)));
    }
}

/// The program's output going to the log.
pub struct Log {
    done: mpsc::Receiver<()>,
}

fn point(to: RawFd, at: RawFd) -> io::Result<()> {
    // SAFETY: dup2 takes any two numbers, and says if one is no descriptor
    if unsafe { libc::dup2(to, at) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Log {
    /// From now on what is printed goes to the log in `folder`.
    pub fn start(folder: &Path, known: Known) -> io::Result<Self> {
        let files = Files::new(folder, MAX_LEN)?;
        let mut ends = [0; 2];
        // SAFETY: the pointer is to two numbers
        if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe2 gave two new descriptors, that nothing else has
        let (from, to) = unsafe { (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1])) };
        let (finished, done) = mpsc::channel();
        thread::Builder::new()
            .name("log".to_owned())
            .spawn(move || {
                write_down(from, files, &known);
                let _ = finished.send(());
            })?;
        for output in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            point(to.as_raw_fd(), output)?;
        }
        Ok(Self { done })
    }

    /// Waits for what was printed to be written. What comes later is lost.
    pub fn finish(self) {
        let _ = io::stdout().flush();
        let Ok(nowhere) = OpenOptions::new().write(true).open("/dev/null") else {
            return;
        };
        for output in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            let _ = point(nowhere.as_raw_fd(), output);
        }
        let _ = self.done.recv_timeout(END_LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::tests::Folder;

    fn read(folder: &Folder, name: &str) -> String {
        fs::read_to_string(folder.0.join(name)).unwrap_or_default()
    }

    #[test]
    fn test_it_does_not_grow_without_end_and_only_the_user_reads_it() {
        let folder = Folder::new();
        for run in 0..3 {
            let lines: String = (0..500).map(|n| format!("run {run} line {n}\n")).collect();
            let files = Files::new(&folder.0, 5000).unwrap();
            write_down(lines.as_bytes(), files, &Known::default());
        }
        for name in [FILE, OLD_FILE] {
            let metadata = fs::metadata(folder.0.join(name)).unwrap();
            assert!((1..=5000).contains(&metadata.len()), "{}", metadata.len());
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 2);
        assert!(read(&folder, FILE).ends_with(" run 2 line 499\n"));
    }

    #[test]
    fn test_nothing_that_tells_is_written() {
        let folder = Folder::new();
        let known = Known::default();
        known.add("a/secret+without_a_digit/in_it");
        known.add("stream.example");
        let long = "x ".repeat(3000);
        let text = format!(
            "bearer a/secret+without_a_digit/in_it here\nto stream.example from 203.0.113.7\n\
             https://stream.example/room/0b8f7a52-9d1c-4c55-8a5e-1f0e2d3c4b5a\n\
             {long}0123456789abcdef0123456789abcdef\nthe end"
        );
        let files = Files::new(&folder.0, MAX_LEN).unwrap();
        write_down(text.as_bytes(), files, &known);
        let written = read(&folder, FILE);
        for told in ["secret+", "stream.example", "203.0", "0b8f7a52", "abcdef"] {
            assert!(!written.contains(told), "{told}");
        }
        assert!(written.contains(" bearer (...) here\n"));
        assert!(written.ends_with(" the end\n"));
        assert_eq!(written.lines().count(), 5);
    }
}
