//! What is kept for the abuse that somebody may complain of: who transmitted, who watched, when, and
//! how much was relayed for them, by address. Never a link, a room's id, a token, an SDP or an ICE
//! candidate: nothing here takes one.
//!
//! A file for each day (UTC), which goes [`KEEP_DAYS`] after that day ends. The directory is closed to
//! all but root and the server's own user.

use crate::guard::unix_now;
use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const KEEP_DAYS: i64 = 30;
pub const DEFAULT_MAX_MB: u64 = 100;

/// Days since 1970-01-01.
pub fn day_of(unix: u64) -> i64 {
    (unix / 86_400) as i64
}

/// `2026-12-31`, of days since 1970-01-01 (Howard Hinnant's civil_from_days).
pub fn date(day: i64) -> String {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{:02}", doy - (153 * mp + 2) / 5 + 1)
}

fn time(unix: u64) -> String {
    let secs = unix % 86_400;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    format!("{}T{h:02}:{m:02}:{s:02}Z", date(day_of(unix)))
}

pub struct Record {
    directory: Option<PathBuf>,
    /// A day's share of the whole
    max_day: u64,
    /// Whether the last write failed, which is told once
    failed: Mutex<bool>,
}

impl Record {
    pub fn new(directory: Option<PathBuf>, max_mb: u64) -> Self {
        Self {
            directory,
            // Today's, the 30 before, and the one about to go
            max_day: max_mb * 1_000_000 / (KEEP_DAYS as u64 + 2),
            failed: Mutex::new(false),
        }
    }

    /// A line of today's. One about a viewer leaves room for the others: rooms are few.
    pub fn write(&self, text: &str, viewer: bool) {
        self.write_at(unix_now(), text, viewer);
    }

    fn write_at(&self, now: u64, text: &str, viewer: bool) {
        let Some(directory) = &self.directory else {
            return;
        };
        let max = if viewer {
            self.max_day / 5 * 4
        } else {
            self.max_day
        };
        let done = append(directory, now, text, max);
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = &done
            && !*failed
        {
            eprintln!("signaling-server: WARNING: the record of abuse cannot be written: {e}");
        }
        *failed = done.is_err();
    }

    /// Removes the days that are over their time.
    pub fn sweep(&self) {
        self.sweep_at(unix_now());
    }

    fn sweep_at(&self, now: u64) {
        let Some(directory) = &self.directory else {
            return;
        };
        let first = format!("{}.log", date(day_of(now) - KEEP_DAYS));
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Dates written like this sort as they are
            if is_a_day(&name) && *name < *first {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn is_a_day(name: &str) -> bool {
    name.len() == "2026-12-31.log".len()
        && name.ends_with(".log")
        && name[..10].bytes().all(|c| c.is_ascii_digit() || c == b'-')
}

fn append(directory: &Path, now: u64, text: &str, max: u64) -> std::io::Result<()> {
    let file = directory.join(format!("{}.log", date(day_of(now))));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(file)?;
    let line = format!("{} {text}\n", time(now));
    if file.metadata()?.len() + line.len() as u64 > max {
        return Err(std::io::Error::other("today's is full"));
    }
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn test_dates() {
        for (unix, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_399, "2000-02-28T23:59:59Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_798_761_599, "2026-12-31T23:59:59Z"),
            (1_798_761_600, "2027-01-01T00:00:00Z"),
        ] {
            assert_eq!(time(unix), text);
        }
    }

    #[test]
    fn test_a_day_goes_30_days_after_its_end_and_nothing_else_does() {
        let dir = std::env::temp_dir().join(format!("record-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let record = Record::new(Some(dir.clone()), 100);
        let start = 1_798_675_200; // 2026-12-31
        record.write_at(start, "room=1 made ip=192.0.2.1", false);
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let first = dir.join("2026-12-31.log");
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            "2026-12-31T00:00:00Z room=1 made ip=192.0.2.1\n"
        );
        let mode = std::fs::metadata(&first).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        record.sweep_at(start + 31 * 86_400 - 1);
        assert!(first.exists());
        record.sweep_at(start + 31 * 86_400);
        assert!(!first.exists() && dir.join("notes.txt").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_a_day_has_its_size_and_the_viewers_do_not_take_it_all() {
        let dir = std::env::temp_dir().join(format!("record-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let record = Record::new(Some(dir.clone()), 1);
        for _ in 0..2000 {
            record.write_at(0, "room=1 viewer ip=192.0.2.1", true);
        }
        let size = || std::fs::metadata(dir.join("1970-01-01.log")).unwrap().len();
        let viewers = size();
        assert!((24_000..=25_000).contains(&viewers), "{viewers}");
        for _ in 0..2000 {
            record.write_at(0, "room=2 made ip=192.0.2.1", false);
        }
        assert!((30_000..=31_250).contains(&size()), "{}", size());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
