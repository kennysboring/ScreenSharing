//! What keeps one address from using up the server: how often it may do each thing, and the
//! addresses the administrator blocked. How many rooms and viewers there are at once is counted from
//! the rooms themselves (see `rooms`), and the connections where they are accepted (`limits`).
//!
//! Who somebody is comes from the TCP connection and from nothing else: no header is ever read for
//! it. An IPv6 client counts by its /64, where it may take any address it likes.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fmt,
    net::{IpAddr, Ipv6Addr},
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;

/// An IPv4 address, or an IPv6 /64: what the limits and the blocks count by.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Place(IpAddr);

impl Place {
    pub fn of(ip: IpAddr) -> Self {
        // An IPv4 client of a listener on [::] comes as ::ffff:a.b.c.d
        match ip.to_canonical() {
            IpAddr::V6(v6) => {
                let [a, b, c, d, ..] = v6.segments();
                Self(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into())
            }
            v4 => Self(v4),
        }
    }

    /// An address as the administrator writes it, or a /64 as the lists show it.
    pub fn parse(text: &str) -> Option<Self> {
        let ip = match text.strip_suffix("/64") {
            Some(prefix) => prefix.parse().ok().filter(IpAddr::is_ipv6)?,
            None => text.parse().ok()?,
        };
        Some(Self::of(ip))
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        if self.0.is_ipv6() {
            f.write_str("/64")
        } else {
            Ok(())
        }
    }
}

/// So many at once, and then so many in a time: `BURST:COUNT/PERIOD`, as in `5:20/h`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Rate {
    burst: f64,
    per_second: f64,
}

impl Rate {
    pub const fn new(burst: u32, count: u32, period_secs: u32) -> Self {
        Self {
            burst: burst as f64,
            per_second: count as f64 / period_secs as f64,
        }
    }

    pub fn parse(value: &OsStr) -> Option<Self> {
        let (burst, rest) = value.to_str()?.split_once(':')?;
        let (count, period) = rest.split_once('/')?;
        let period = match period {
            "s" => 1,
            "m" => 60,
            "h" => 3600,
            _ => return None,
        };
        let whole = |text: &str| {
            text.parse::<u32>()
                .ok()
                .filter(|n| (1..=1_000_000).contains(n))
        };
        Some(Self::new(whole(burst)?, whole(count)?, period))
    }
}

/// What is left of a [`Rate`] for one user of it.
#[derive(Clone, Copy, Debug)]
pub struct Bucket {
    left: f64,
    at: Instant,
}

impl Bucket {
    pub fn full(rate: Rate, now: Instant) -> Self {
        Self {
            left: rate.burst,
            at: now,
        }
    }

    fn fill(&mut self, rate: Rate, now: Instant) {
        let since = now.saturating_duration_since(self.at).as_secs_f64();
        self.left = (self.left + since * rate.per_second).min(rate.burst);
        self.at = now;
    }

    /// Takes `cost` if it is there. A refusal costs nothing, so who keeps trying gets in as soon as
    /// there is a place.
    pub fn take(&mut self, rate: Rate, cost: f64, now: Instant) -> bool {
        self.fill(rate, now);
        // The sums are not exact: 1 may come out as 0.999...
        let there = self.left + 1e-6 >= cost;
        if there {
            self.left -= cost;
        }
        there
    }

    /// Takes `cost` even if it is not there, and says how long until it would have been.
    fn owe(&mut self, rate: Rate, cost: f64, now: Instant) -> Duration {
        self.fill(rate, now);
        self.left -= cost;
        if self.left >= 0.0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(-self.left / rate.per_second)
    }
}

/// The messages of one WebSocket. Over the rate it is read more slowly, and the sender waits: no
/// connection is closed for it, and nobody else's is slower.
pub struct Reading {
    rate: Rate,
    bucket: Bucket,
    /// Nothing is read before this
    pub until: Instant,
}

impl Reading {
    /// Bytes that count as one message.
    const MESSAGE: usize = 4096;

    pub fn new(rate: Rate) -> Self {
        let now = Instant::now();
        Self {
            rate,
            bucket: Bucket::full(rate, now),
            until: now,
        }
    }

    pub fn ready(&self) -> bool {
        self.until <= Instant::now()
    }

    /// A message of `bytes` came.
    pub fn came(&mut self, bytes: usize) {
        let cost = bytes.div_ceil(Self::MESSAGE).max(1) as f64;
        let now = Instant::now();
        self.until = now + self.bucket.owe(self.rate, cost, now);
    }
}

/// Every limit but the open connections. In [`Limits::default`], the recommended ones.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub rooms: usize,
    pub rooms_per_ip: usize,
    pub viewers_per_room: usize,
    pub viewers_per_ip: usize,
    /// Rooms made, by address
    pub room_rate: Rate,
    /// Viewers let into one room, from everywhere
    pub join_rate: Rate,
    /// Viewers let into one room from one address: less, so that one cannot shut the others out
    pub join_rate_per_ip: Rate,
    /// Viewers who lost their connection and come back, by room and address: apart from the others
    pub return_rate: Rate,
    /// New connections, by address
    pub connection_rate: Rate,
    /// HTTP requests, by address
    pub request_rate: Rate,
    /// The viewer page, by address; uncompressed it counts as 3
    pub page_rate: Rate,
    /// Messages of one WebSocket
    pub host_messages: Rate,
    pub viewer_messages: Rate,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            rooms: 30,
            rooms_per_ip: 3,
            viewers_per_room: 5,
            viewers_per_ip: 15,
            room_rate: Rate::new(5, 20, 3600),
            join_rate: Rate::new(20, 20, 60),
            join_rate_per_ip: Rate::new(10, 10, 60),
            return_rate: Rate::new(30, 30, 60),
            connection_rate: Rate::new(120, 120, 60),
            request_rate: Rate::new(120, 120, 60),
            page_rate: Rate::new(30, 30, 60),
            // The host answers for 5 viewers at once, each with an offer and its candidates
            host_messages: Rate::new(300, 20, 1),
            viewer_messages: Rate::new(60, 5, 1),
        }
    }
}

/// How often a blocked address gets a connection, only to be told so.
const TOLD: Rate = Rate::new(3, 3, 60);

/// What a [`Rate`] is counted for.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Use {
    Room(Place),
    Join(u32),
    JoinFrom(u32, Place),
    Return(u32, Place),
    Connection(Place),
    Request(Place),
    Page(Place),
    Told(Place),
}

/// An address that may not come in.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Block {
    pub place: Place,
    /// Unix seconds
    pub until: u64,
    pub reason: String,
}

#[derive(Default)]
struct Inner {
    buckets: HashMap<Use, Bucket>,
    blocks: HashMap<Place, Block>,
    /// Rooms the administrator closed, by [`room_mark`], until when they are remembered (unix
    /// seconds): whoever had one is told so, and the streamer does not take it for a server that
    /// started again, which would have it make another
    ended: HashMap<Mark, u64>,
}

/// SHA-256 of a room's id: enough to know it again, and good for nothing else.
type Mark = [u8; 32];

fn room_mark(room_id: &str) -> Mark {
    let digest = ring::digest::digest(&ring::digest::SHA256, room_id.as_bytes());
    let mut mark = [0; 32];
    mark.copy_from_slice(digest.as_ref());
    mark
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The rates in use and the blocks. Its lock may be taken with the rooms' held, never the other way
/// round.
pub struct Guard {
    pub limits: Limits,
    /// How long a closed room is remembered: no room lives longer
    remember: Duration,
    next_number: AtomicU32,
    inner: Mutex<Inner>,
    /// Where the blocks and the closed rooms are kept across restarts
    file: Option<PathBuf>,
}

impl Guard {
    /// Without a file: what is blocked is forgotten with the process.
    pub fn new(limits: Limits, remember: Duration) -> Self {
        Self {
            limits,
            remember,
            // Not from 1: an order for a room listed before a restart must not find another
            next_number: AtomicU32::new((100 + uuid::Uuid::new_v4().as_u128() as u32 % 900) * 100),
            inner: Mutex::default(),
            file: None,
        }
    }

    /// With what `file` has. One that cannot be read must not keep the server down: it is set aside
    /// and told.
    pub fn with_file(limits: Limits, remember: Duration, file: PathBuf) -> Self {
        let mut guard = Self::new(limits, remember);
        match std::fs::read_to_string(&file) {
            Ok(text) => match read_state(&text) {
                Some((blocks, ended)) => {
                    let inner = guard
                        .inner
                        .get_mut()
                        .unwrap_or_else(PoisonError::into_inner);
                    inner.blocks = blocks;
                    inner.ended = ended;
                }
                None => {
                    let aside = file.with_extension("broken");
                    let kept = std::fs::rename(&file, &aside);
                    eprintln!(
                        "signaling-server: WARNING: the blocks in {} cannot be read: starting \
                         without any{}",
                        file.display(),
                        if kept.is_ok() {
                            " (set aside as .broken)"
                        } else {
                            ""
                        }
                    );
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!(
                "signaling-server: WARNING: the blocks in {} cannot be read: {e}",
                file.display()
            ),
        }
        guard.file = Some(file);
        guard
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes `cost` from every one of `uses`, or nothing if one of them does not have it.
    fn take(&self, uses: &[(Use, Rate)], cost: f64) -> bool {
        let now = Instant::now();
        let mut inner = self.inner();
        let mut taken = Vec::with_capacity(uses.len());
        for &(what, rate) in uses {
            let mut bucket = inner
                .buckets
                .get(&what)
                .copied()
                .unwrap_or_else(|| Bucket::full(rate, now));
            if !bucket.take(rate, cost, now) {
                return false;
            }
            taken.push((what, bucket));
        }
        inner.buckets.extend(taken);
        true
    }

    /// The administrator's number for a new room.
    pub fn next_number(&self) -> u32 {
        self.next_number.fetch_add(1, Ordering::Relaxed)
    }

    pub fn may_make_room(&self, from: IpAddr) -> bool {
        self.take(&[(Use::Room(Place::of(from)), self.limits.room_rate)], 1.0)
    }

    /// `back`: one that this room had, with the call it had.
    pub fn may_join(&self, room: u32, from: IpAddr, back: bool) -> bool {
        let (place, limits) = (Place::of(from), &self.limits);
        if back {
            return self.take(&[(Use::Return(room, place), limits.return_rate)], 1.0);
        }
        self.take(
            &[
                (Use::JoinFrom(room, place), limits.join_rate_per_ip),
                (Use::Join(room), limits.join_rate),
            ],
            1.0,
        )
    }

    pub fn may_connect(&self, from: IpAddr) -> bool {
        let what = Use::Connection(Place::of(from));
        self.take(&[(what, self.limits.connection_rate)], 1.0)
    }

    /// A connection for a blocked address.
    pub fn may_be_told(&self, from: IpAddr) -> bool {
        self.take(&[(Use::Told(Place::of(from)), TOLD)], 1.0)
    }

    pub fn may_ask(&self, from: IpAddr) -> bool {
        let what = Use::Request(Place::of(from));
        self.take(&[(what, self.limits.request_rate)], 1.0)
    }

    pub fn may_get_page(&self, from: IpAddr, compressed: bool) -> bool {
        let cost = if compressed { 1.0 } else { 3.0 };
        let what = Use::Page(Place::of(from));
        self.take(&[(what, self.limits.page_rate)], cost)
    }

    pub fn is_blocked(&self, ip: IpAddr) -> bool {
        let now = unix_now();
        let inner = self.inner();
        let block = inner.blocks.get(&Place::of(ip));
        block.is_some_and(|block| block.until > now)
    }

    /// The administrator closed this room.
    pub fn has_ended(&self, room_id: &str) -> bool {
        let now = unix_now();
        let inner = self.inner();
        let until = inner.ended.get(&room_mark(room_id));
        until.is_some_and(|until| *until > now)
    }

    /// The error is that of writing it down: it counts all the same, until the server stops.
    pub fn end_rooms<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
        let until = unix_now().saturating_add(self.remember.as_secs());
        let mut inner = self.inner();
        inner
            .ended
            .extend(ids.into_iter().map(|id| (room_mark(id), until)));
        self.keep(&inner)
    }

    /// The same for the error.
    pub fn block(&self, block: Block) -> Result<(), String> {
        let mut inner = self.inner();
        inner.blocks.insert(block.place, block);
        self.keep(&inner)
    }

    /// Whether it was blocked. The same for the error.
    pub fn unblock(&self, place: Place) -> Result<bool, String> {
        let mut inner = self.inner();
        let was = inner.blocks.remove(&place);
        let was = was.is_some_and(|block| block.until > unix_now());
        self.keep(&inner).map(|()| was)
    }

    /// Those in force, the first to end first.
    pub fn blocks(&self) -> Vec<Block> {
        let now = unix_now();
        let inner = self.inner();
        let in_force = inner.blocks.values().filter(|block| block.until > now);
        let mut blocks: Vec<Block> = in_force.cloned().collect();
        blocks.sort_by_key(|block| (block.until, block.place.to_string()));
        blocks
    }

    pub fn keeps_blocks(&self) -> bool {
        self.file.is_some()
    }

    /// Forgets what no longer says anything: the rates back at their full burst, and what ended.
    pub fn sweep(&self) {
        let (now, clock) = (unix_now(), Instant::now());
        let limits = self.limits;
        let mut inner = self.inner();
        inner.buckets.retain(|what, bucket| {
            let rate = match what {
                Use::Room(_) => limits.room_rate,
                Use::Join(_) => limits.join_rate,
                Use::JoinFrom(..) => limits.join_rate_per_ip,
                Use::Return(..) => limits.return_rate,
                Use::Connection(_) => limits.connection_rate,
                Use::Request(_) => limits.request_rate,
                Use::Page(_) => limits.page_rate,
                Use::Told(_) => TOLD,
            };
            bucket.fill(rate, clock);
            bucket.left < rate.burst
        });
        inner.blocks.retain(|_, block| block.until > now);
        inner.ended.retain(|_, until| *until > now);
    }

    fn keep(&self, inner: &Inner) -> Result<(), String> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        write_whole(file, &state_text(inner), 0o600).map_err(|e| format!("{}: {e}", file.display()))
    }
}

/// Replaces `file` at once: whoever reads it finds the old text or the new, whatever happens.
pub fn write_whole(file: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let new = file.with_extension("new");
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&new)?;
    out.write_all(text.as_bytes())?;
    out.sync_all()?;
    std::fs::rename(&new, file)
}

/// A line each: `block UNTIL PLACE REASON` and `ended UNTIL MARK`, after one that says what it is.
const STATE_HEADER: &str = "screensharing-blocks 1";

fn state_text(inner: &Inner) -> String {
    use fmt::Write;
    let mut text = format!("{STATE_HEADER}\n");
    for block in inner.blocks.values() {
        let _ = writeln!(
            text,
            "block {} {} {}",
            block.until, block.place, block.reason
        );
    }
    for (mark, until) in &inner.ended {
        let _ = write!(text, "ended {until} ");
        for byte in mark {
            let _ = write!(text, "{byte:02x}");
        }
        text.push('\n');
    }
    text
}

type State = (HashMap<Place, Block>, HashMap<Mark, u64>);

fn read_state(text: &str) -> Option<State> {
    let mut lines = text.lines();
    if lines.next()? != STATE_HEADER {
        return None;
    }
    let (mut blocks, mut ended) = State::default();
    for line in lines {
        let mut parts = line.splitn(4, ' ');
        let (what, until) = (parts.next()?, parts.next()?.parse().ok()?);
        let who = parts.next()?;
        match what {
            "block" => {
                let place = Place::parse(who)?;
                let reason = parts.next().unwrap_or_default().to_owned();
                let block = Block {
                    place,
                    until,
                    reason,
                };
                blocks.insert(place, block);
            }
            "ended" => {
                let mut mark = [0; 32];
                if who.len() != 64 || !who.is_ascii() {
                    return None;
                }
                for (i, byte) in mark.iter_mut().enumerate() {
                    *byte = u8::from_str_radix(&who[2 * i..2 * i + 2], 16).ok()?;
                }
                ended.insert(mark, until);
            }
            _ => return None,
        }
    }
    Some((blocks, ended))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn guard() -> Guard {
        Guard::new(Limits::default(), Duration::from_secs(3600))
    }

    async fn pass(secs: u64) {
        tokio::time::advance(Duration::from_secs(secs)).await;
    }

    /// How many of `n` in a row are let through.
    fn count(n: usize, may: impl Fn() -> bool) -> usize {
        (0..n).filter(|_| may()).count()
    }

    #[test]
    fn test_who_somebody_is() {
        let same = |a: &str, b: &str| Place::of(ip(a)) == Place::of(ip(b));
        assert!(same("2001:db8:1:2::1", "2001:db8:1:2:ffff:ffff:ffff:ffff"));
        assert!(!same("2001:db8:1:2::1", "2001:db8:1:3::1"));
        assert!(!same("192.0.2.1", "192.0.2.2"));
        assert!(same("192.0.2.1", "::ffff:192.0.2.1"), "one IPv4 client");
        for (written, shown) in [
            ("192.0.2.1", "192.0.2.1"),
            ("2001:db8:1:2:3::4", "2001:db8:1:2::/64"),
            ("2001:db8:1:2::/64", "2001:db8:1:2::/64"),
            ("::ffff:192.0.2.1", "192.0.2.1"),
        ] {
            assert_eq!(Place::parse(written).unwrap().to_string(), shown);
        }
        for bad in [
            "",
            "x",
            "192.0.2.1/64",
            "192.0.2.0/24",
            "2001:db8::/48",
            "1.2.3",
        ] {
            assert_eq!(Place::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_rates_as_written() {
        let parse = |text: &str| Rate::parse(OsStr::new(text));
        assert_eq!(parse("5:20/h"), Some(Rate::new(5, 20, 3600)));
        assert_eq!(parse("60:5/s"), Some(Rate::new(60, 5, 1)));
        assert_eq!(parse("20:20/m"), Some(Rate::new(20, 20, 60)));
        for bad in [
            "", "5", "5:20", "0:1/s", "1:0/s", "5:20/d", "-1:2/s", "1:2/s ", "1.5:2/s",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_rooms_5_at_once_and_20_an_hour_for_each_address() {
        let guard = guard();
        let (one, other) = (ip("192.0.2.1"), ip("192.0.2.2"));
        assert_eq!(count(50, || guard.may_make_room(one)), 5);
        // Nobody else pays for it
        assert_eq!(count(50, || guard.may_make_room(other)), 5);
        // A refusal costs nothing: the next is there 3 minutes after, tried however often
        pass(179).await;
        assert_eq!(count(50, || guard.may_make_room(one)), 0);
        pass(1).await;
        assert_eq!(count(50, || guard.may_make_room(one)), 1);
        let mut hour = 0;
        for _ in 0..3600 {
            pass(1).await;
            hour += count(3, || guard.may_make_room(one));
        }
        assert_eq!(hour, 20);
    }

    #[tokio::test(start_paused = true)]
    async fn test_one_address_cannot_shut_the_others_out_of_a_room() {
        let guard = guard();
        let (bad, good) = (ip("192.0.2.1"), ip("192.0.2.2"));
        assert_eq!(count(100, || guard.may_join(1, bad, false)), 10);
        assert_eq!(count(5, || guard.may_join(1, good, false)), 5, "still room");
        assert_eq!(
            count(5, || guard.may_join(2, bad, false)),
            5,
            "another room"
        );
        // The refused ones took nothing from what the room has for all: 20, and 15 are used
        assert_eq!(count(100, || guard.may_join(1, ip("192.0.2.3"), false)), 5);
        // And who had the room comes back whatever the others did
        assert_eq!(count(5, || guard.may_join(1, good, true)), 5);
        assert_eq!(count(100, || guard.may_join(1, bad, true)), 30);
        assert_eq!(count(5, || guard.may_join(1, good, true)), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_an_ipv6_network_is_one_and_many_addresses_are_forgotten() {
        let guard = guard();
        let all = |n: u32| ip(&format!("2001:db8:1:2::{n:x}"));
        let let_in = (1..=500).filter(|n| guard.may_connect(all(*n))).count();
        assert_eq!(let_in, 120);
        for n in 0..5000_u32 {
            assert!(
                guard.may_connect(IpAddr::V4((0x0a00_0000 + n).into())),
                "{n}"
            );
        }
        assert_eq!(guard.inner().buckets.len(), 5001);
        pass(1).await;
        guard.sweep();
        assert_eq!(guard.inner().buckets.len(), 1, "only who still has a debt");
        pass(60).await;
        guard.sweep();
        assert!(guard.inner().buckets.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_an_uncompressed_page_costs_as_3() {
        let guard = guard();
        assert_eq!(count(100, || guard.may_get_page(ip("192.0.2.1"), true)), 30);
        assert_eq!(
            count(100, || guard.may_get_page(ip("192.0.2.2"), false)),
            10
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_flood_of_messages_is_read_at_the_rate() {
        let mut reading = Reading::new(Rate::new(60, 5, 1));
        let begun = Instant::now();
        for _ in 0..110 {
            tokio::time::sleep_until(reading.until).await;
            assert!(reading.ready());
            reading.came(100);
        }
        // 60 at once, and the 50 more at 5 a second (the last one is owed)
        let took = begun.elapsed().as_secs_f64();
        assert!((9.0..=10.1).contains(&took), "{took}");
        // One of 64 KB is 16 of them
        tokio::time::sleep(Duration::from_secs(60)).await;
        for _ in 0..3 {
            reading.came(64 * 1024);
            assert!(reading.ready());
        }
        reading.came(64 * 1024);
        assert!(!reading.ready());
    }

    fn block(place: &str, secs: u64, reason: &str) -> Block {
        Block {
            place: Place::parse(place).unwrap(),
            until: unix_now() + secs,
            reason: reason.to_owned(),
        }
    }

    fn state_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("guard-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("blocks")
    }

    fn open(file: &Path) -> Guard {
        Guard::with_file(
            Limits::default(),
            Duration::from_secs(3600),
            file.to_owned(),
        )
    }

    #[test]
    fn test_blocks_and_closed_rooms_survive_a_restart() {
        use std::os::unix::fs::PermissionsExt;
        let file = state_file("restart");
        let guard = open(&file);
        assert!(!guard.is_blocked(ip("192.0.2.1")));
        guard
            .block(block("192.0.2.1", 3600, "with a reason"))
            .unwrap();
        guard.block(block("2001:db8:1:2::9", 60, "")).unwrap();
        guard.block(block("192.0.2.3", 0, "over")).unwrap();
        guard.end_rooms(["the-room-id"]).unwrap();

        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("the-room-id"), "never the id");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let again = open(&file);
        for (from, blocked) in [
            ("192.0.2.1", true),
            ("::ffff:192.0.2.1", true),
            ("192.0.2.2", false),
            ("2001:db8:1:2:a::1", true),
            ("2001:db8:1:3::1", false),
            ("192.0.2.3", false),
        ] {
            assert_eq!(again.is_blocked(ip(from)), blocked, "{from}");
        }
        assert!(again.has_ended("the-room-id") && !again.has_ended("another"));
        let listed = again.blocks();
        assert_eq!(listed.len(), 2, "not the one that is over");
        assert_eq!(listed[1].reason, "with a reason");
        assert_eq!(again.unblock(Place::parse("192.0.2.1").unwrap()), Ok(true));
        assert_eq!(again.unblock(Place::parse("192.0.2.1").unwrap()), Ok(false));
        assert!(!open(&file).is_blocked(ip("192.0.2.1")));
    }

    #[test]
    fn test_a_broken_file_is_set_aside_and_one_that_cannot_be_written_is_told() {
        let file = state_file("broken");
        for broken in [
            "",
            "nonsense",
            "screensharing-blocks 1\nblock soon 192.0.2.1 x\n",
        ] {
            std::fs::write(&file, broken).unwrap();
            let guard = open(&file);
            assert!(guard.blocks().is_empty());
            let aside = std::fs::read_to_string(file.with_extension("broken")).unwrap();
            assert_eq!(aside, broken);
            guard.block(block("192.0.2.1", 60, "")).unwrap();
            assert!(open(&file).is_blocked(ip("192.0.2.1")));
        }
        let nowhere = open(Path::new("/nonexistent/blocks"));
        assert!(nowhere.block(block("192.0.2.1", 60, "")).is_err());
        assert!(nowhere.is_blocked(ip("192.0.2.1")), "in force all the same");
    }
}
