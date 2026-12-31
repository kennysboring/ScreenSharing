//! `signaling-server relay-meter DIRECTORY MIN-MAX`: reads coturn's log on its standard input and
//! keeps in DIRECTORY how much each relay session has sent, for the server to read (see `relay`). It
//! runs in coturn's own service, started by coturn-start.sh, and listens nowhere.
//!
//! With `verbose`, coturn 4.6.1 writes a session's traffic every 4096 packets (some 2.4 MB of video)
//! and when it ends, with the username of its credential. The port it relays through comes in the line
//! before that of the new session, if one thread does all the relaying (`relay-threads=1`).
//!
//! coturn also writes the username of who has no credential, as it came, line breaks and all: anybody
//! can put a line in its log. So the genuine ones begin with a key, made at each start and given to
//! coturn as the format of its timestamps; it comes here in [`KEY_ENV`]. And which ports are in use is
//! asked of the kernel: one that belongs to no session known here (a coturn whose log says it in
//! another way, say) is told apart, to be stopped instead of relaying uncounted.

use crate::guard::{Bucket, Rate, unix_now, write_whole};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, Read},
    net::SocketAddr,
    ops::RangeInclusive,
    path::Path,
    sync::mpsc::{RecvTimeoutError, sync_channel},
    time::{Duration, Instant},
};

pub const KEY_ENV: &str = "SCREENSHARING_RELAY_LOG_KEY";
const CHECK: Duration = Duration::from_secs(1);
/// Written at least this often: the server then knows that the traffic is being counted.
const BEAT_SECS: u64 = 5;
/// How long, and how many of, the sessions that ended are kept for a server that is not running.
const KEEP_ENDED_SECS: u64 = 3600;
const KEEP_ENDED: usize = 2000;
/// The files of coturns of before, which the server has long read by then.
const KEEP_FILES: Duration = Duration::from_secs(86_400);
const LONGEST_LINE: u64 = 4096;
/// What an IPv4 and UDP packet has over what coturn counts: the network's bill has it too.
const HEADERS: u64 = 28;

/// What the server reads: one file for each start of coturn.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
pub struct Usage {
    /// Unix seconds
    pub beat: u64,
    /// By coturn's number, which begins again with it
    pub sessions: BTreeMap<String, Session>,
    /// Ports in use of no session
    #[serde(default)]
    pub strays: BTreeSet<u16>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
pub struct Session {
    pub user: String,
    /// While it is open
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Sent, to both sides
    pub bytes: u64,
    /// Unix seconds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
}

#[derive(Debug, PartialEq)]
enum Line<'a> {
    Port(u16),
    New(&'a str, &'a str),
    Sent(&'a str, u64),
    Closed(&'a str),
}

/// One of coturn's lines, without its key.
fn parse(text: &str) -> Option<Line<'_>> {
    if let Some(addr) = text.strip_prefix("IPv4. Local relay addr: ") {
        let addr: SocketAddr = addr.trim_end().parse().ok()?;
        return Some(Line::Port(addr.port()));
    }
    let (id, text) = text.strip_prefix("session ")?.split_once(": ")?;
    if text.starts_with("closed (") || text.starts_with("delete: ") {
        return Some(Line::Closed(id));
    }
    let (_, rest) = text.split_once("username=<")?;
    // Who has a session has a credential: its username is one that the server made
    let (user, rest) = rest.split_once('>')?;
    if text.starts_with("new, ") {
        return Some(Line::New(id, user));
    }
    if text.starts_with("refreshed, ") && rest.trim_end().ends_with(", lifetime=0") {
        return Some(Line::Closed(id));
    }
    if text.starts_with("usage: ") || text.starts_with("peer usage: ") {
        let number = |name: &str| -> Option<u64> {
            let (_, value) = rest.split_once(name)?;
            value.split(',').next()?.trim().parse().ok()
        };
        let sent = number(", sb=")? + HEADERS * number(", sp=")?;
        return Some(Line::Sent(id, sent));
    }
    None
}

#[derive(Default)]
struct Meter {
    usage: Usage,
    last_port: Option<u16>,
    /// The ports of no session at the check before
    suspects: BTreeSet<u16>,
}

impl Meter {
    fn line(&mut self, text: &str, now: u64) {
        match parse(text) {
            Some(Line::Port(port)) => self.last_port = Some(port),
            Some(Line::New(id, user)) => {
                let session = self.usage.sessions.entry(id.to_owned()).or_default();
                session.user = user.to_owned();
                session.port = self.last_port.take();
                session.ended = None;
            }
            Some(Line::Sent(id, bytes)) => {
                if let Some(session) = self.usage.sessions.get_mut(id) {
                    session.bytes = session.bytes.saturating_add(bytes);
                }
            }
            Some(Line::Closed(id)) => {
                if let Some(session) = self.usage.sessions.get_mut(id) {
                    session.port = None;
                    session.ended.get_or_insert(now);
                }
            }
            None => {}
        }
    }

    /// Once a second, with the relay ports that the kernel says are in use.
    fn check(&mut self, in_use: &BTreeSet<u16>, now: u64) {
        let sessions = &mut self.usage.sessions;
        let owned: BTreeSet<u16> = sessions.values().filter_map(|s| s.port).collect();
        let loose: BTreeSet<u16> = in_use.difference(&owned).copied().collect();
        // Twice in a row: a port is in use an instant before its session is told
        self.usage.strays = loose.intersection(&self.suspects).copied().collect();
        self.suspects = loose;

        sessions.retain(|_, s| s.ended.is_none_or(|at| at + KEEP_ENDED_SECS > now));
        let mut ended: Vec<(u64, String)> = sessions
            .iter()
            .filter_map(|(id, s)| Some((s.ended?, id.clone())))
            .collect();
        if ended.len() > KEEP_ENDED {
            ended.sort_unstable();
            for (_, id) in &ended[..ended.len() - KEEP_ENDED] {
                sessions.remove(id);
            }
        }
    }
}

/// The local ports of /proc/net/udp's lines that are in `range`.
fn ports_in_use(table: &str, range: &RangeInclusive<u16>) -> BTreeSet<u16> {
    let port = |line: &str| {
        let (_, port) = line.split_whitespace().nth(1)?.rsplit_once(':')?;
        u16::from_str_radix(port, 16).ok()
    };
    let ports = table.lines().skip(1).filter_map(port);
    ports.filter(|port| range.contains(port)).collect()
}

/// What coturn has to say to who runs it, for the journal: its errors and its listeners, without
/// anybody's address or name.
fn for_the_journal(text: &str) -> Option<String> {
    let told = text.contains("ERROR") || text.contains("WARNING") || text.contains("listener open");
    if !told || text.contains('<') || text.starts_with("session ") {
        return None;
    }
    let word = |word: &str| {
        // Whatever could be one goes, with what is stuck to it
        let digits = word.bytes().filter(u8::is_ascii_digit).count();
        let marks = word.bytes().filter(|c| b".:".contains(c)).count();
        if digits > 0 && marks > 1 {
            "(address)".to_owned()
        } else {
            word.chars().filter(|c| !c.is_control()).collect()
        }
    };
    let words: Vec<String> = text.split_whitespace().take(60).map(word).collect();
    Some(words.join(" "))
}

fn arguments(args: &[String]) -> Option<(&Path, RangeInclusive<u16>)> {
    let [directory, range] = args else {
        return None;
    };
    let (min, max) = range.split_once('-')?;
    Some((Path::new(directory), min.parse().ok()?..=max.parse().ok()?))
}

/// Until coturn ends. The error is for stderr.
pub fn command(args: &[String]) -> Result<(), String> {
    let (directory, range) =
        arguments(args).ok_or("usage: signaling-server relay-meter DIRECTORY MIN-MAX")?;
    let key = std::env::var(KEY_ENV)
        .ok()
        .filter(|key| key.len() >= 16)
        .ok_or_else(|| format!("{KEY_ENV} must have the key of coturn's log"))?;
    let start = format!("{key}: ");
    forget_old_files(directory);
    let file = directory.join(format!("{}.json", uuid::Uuid::new_v4().simple()));

    // Bounded: a flood makes coturn wait, and nothing is lost
    let (lines, coming) = sync_channel::<Vec<u8>>(4096);
    std::thread::spawn(move || {
        let mut log = std::io::stdin().lock();
        loop {
            let mut line = Vec::new();
            match (&mut log).take(LONGEST_LINE).read_until(b'\n', &mut line) {
                Ok(1..) => {
                    if lines.send(line).is_err() {
                        break;
                    }
                }
                Ok(0) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });

    let mut meter = Meter::default();
    let mut written = Usage::default();
    let talk = Rate::new(100, 20, 60);
    let mut words = Bucket::full(talk, tokio::time::Instant::now());
    let mut failed = false;
    let mut next = Instant::now();
    loop {
        let more = coming.recv_timeout(next.saturating_duration_since(Instant::now()));
        if let Ok(line) = &more {
            let line = String::from_utf8_lossy(line);
            if let Some(text) = line.strip_prefix(&start) {
                meter.line(text, unix_now());
                if let Some(text) = for_the_journal(text)
                    && words.take(talk, 1.0, tokio::time::Instant::now())
                {
                    eprintln!("coturn: {text}");
                }
            }
        }
        let over = matches!(more, Err(RecvTimeoutError::Disconnected));
        if over || Instant::now() >= next {
            next = Instant::now() + CHECK;
            let now = unix_now();
            let table = std::fs::read_to_string("/proc/net/udp").unwrap_or_default();
            meter.check(&ports_in_use(&table, &range), now);
            if over {
                for session in meter.usage.sessions.values_mut() {
                    session.port = None;
                    session.ended.get_or_insert(now);
                }
                meter.usage.strays.clear();
            }
            meter.usage.beat = written.beat;
            if meter.usage != written || now.abs_diff(written.beat) >= BEAT_SECS {
                meter.usage.beat = now;
                match keep(&file, &meter.usage) {
                    Ok(()) => (written, failed) = (meter.usage.clone(), false),
                    // The server sees no beat, and gives no relay; tried again in a second
                    Err(e) if !failed => {
                        eprintln!("relay-meter: {}: {e}", file.display());
                        failed = true;
                    }
                    Err(_) => {}
                }
            }
        }
        if over {
            return Ok(());
        }
    }
}

fn keep(file: &Path, usage: &Usage) -> std::io::Result<()> {
    write_whole(file, &serde_json::to_string(usage)?, 0o640)
}

fn forget_old_files(directory: &Path) {
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).ok();
        let old = old.and_then(|at| at.elapsed().ok());
        if old.is_some_and(|age| age > KEEP_FILES) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "000000000000000003";
    const USER: &str = "1700000120:0123456789abcdef.0a1b";

    fn ports(all: &[u16]) -> BTreeSet<u16> {
        all.iter().copied().collect()
    }

    /// The lines as coturn 4.6.1 wrote them, without the key.
    fn begin(meter: &mut Meter, id: &str, port: u16) {
        meter.line(&format!("IPv4. Local relay addr: 192.0.2.1:{port}\n"), 1);
        meter.line(
            &format!("session {id}: new, realm=<x>, username=<{USER}>, lifetime=600\n"),
            1,
        );
    }

    #[test]
    fn test_a_session_from_the_beginning_to_the_end() {
        let mut meter = Meter::default();
        begin(&mut meter, ID, 49_170);
        for line in [
            format!(
                "session {ID}: realm <x> user <{USER}>: incoming packet ALLOCATE processed, success"
            ),
            format!("session {ID}: peer 192.0.2.7 lifetime updated: 300"),
            format!(
                "session {ID}: usage: realm=<x>, username=<{USER}>, rp=3, rb=248, sp=2048, sb=2462472\n"
            ),
            format!(
                "session {ID}: peer usage: realm=<x>, username=<{USER}>, rp=2045, rb=2454000, sp=10, sb=900\n"
            ),
            format!("session {ID}: refreshed, realm=<x>, username=<{USER}>, lifetime=600\n"),
        ] {
            meter.line(&line, 5);
        }
        let sent = 2_462_472 + 28 * 2048 + 900 + 28 * 10;
        let session = meter.usage.sessions[ID].clone();
        assert_eq!(
            (session.user.as_str(), session.port, session.bytes),
            (USER, Some(49_170), sent)
        );
        // It lets go of the port, and what was left to count comes after
        let end = format!("session {ID}: refreshed, realm=<x>, username=<{USER}>, lifetime=0\n");
        meter.line(&end, 9);
        meter.line(
            &format!(
                "session {ID}: usage: realm=<x>, username=<{USER}>, rp=0, rb=0, sp=1, sb=100\n"
            ),
            10,
        );
        meter.line(
            &format!("session {ID}: closed (2nd stage), user <{USER}> realm <x> origin <>, local"),
            11,
        );
        let session = &meter.usage.sessions[ID];
        assert_eq!(
            (session.port, session.ended, session.bytes),
            (None, Some(9), sent + 128)
        );
        // The same number, allocating again
        begin(&mut meter, ID, 49_180);
        let session = &meter.usage.sessions[ID];
        assert_eq!((session.port, session.ended), (Some(49_180), None));
        assert_eq!(session.bytes, sent + 128);
    }

    #[test]
    fn test_a_port_of_no_session_is_a_stray_the_second_time() {
        let mut meter = Meter::default();
        begin(&mut meter, ID, 49_170);
        meter.check(&ports(&[49_170, 49_171]), 2);
        assert!(meter.usage.strays.is_empty());
        meter.check(&ports(&[49_170, 49_171, 49_172]), 3);
        assert_eq!(meter.usage.strays, ports(&[49_171]));
        begin(&mut meter, "4", 49_171);
        meter.check(&ports(&[49_170, 49_171]), 4);
        assert!(meter.usage.strays.is_empty());
    }

    #[test]
    fn test_what_ended_is_forgotten_an_hour_later_or_when_it_is_too_much() {
        let mut meter = Meter::default();
        for n in 0..KEEP_ENDED as u64 + 10 {
            begin(&mut meter, &n.to_string(), 49_170);
            meter.line(&format!("session {n}: closed (2nd stage), user <> "), n + 1);
        }
        begin(&mut meter, "open", 49_170);
        meter.check(&ports(&[49_170]), 3000);
        assert_eq!(meter.usage.sessions.len(), KEEP_ENDED + 1);
        assert!(!meter.usage.sessions.contains_key("9"));
        meter.check(&ports(&[49_170]), 100_000);
        assert_eq!(meter.usage.sessions.len(), 1);
    }

    #[test]
    fn test_the_kernels_table() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue\n\
             100: 0100090A:C025 00000000:0000 07 00000000:00000000\n\
             101: 0100090A:0D96 00000000:0000 07 00000000:00000000\n\
             102: 0100090A:C030 00000000:0000 07 00000000:00000000\n";
        assert_eq!(
            ports_in_use(table, &(49_160..=49_200)),
            ports(&[0xC025, 0xC030])
        );
    }

    #[test]
    fn test_the_journal_gets_errors_and_nobodys_address_or_name() {
        let line = "ERROR: bind: Address already in use 192.0.2.7:3478, (2001:db8::1)\u{1b}[2J";
        assert_eq!(
            for_the_journal(line).unwrap(),
            "ERROR: bind: Address already in use (address) (address)"
        );
        assert_eq!(
            for_the_journal("IPv4. UDP listener opened on: 192.0.2.1:3478").unwrap(),
            "IPv4. UDP listener opened on: (address)"
        );
        for quiet in [
            "ERROR: check_stun_auth: Cannot find credentials of user <somebody>",
            "session 3: peer 192.0.2.7 lifetime updated: 300",
            "IPv4. Local relay addr: 192.0.2.1:49170",
        ] {
            assert_eq!(for_the_journal(quiet), None, "{quiet}");
        }
    }
}
