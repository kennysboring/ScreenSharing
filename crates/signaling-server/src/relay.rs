//! What the TURN relay may send, which is what costs money: so much for a transmission, for the
//! address it comes from in a day, and in all in a day; and near the month's end of it, none that is
//! new. Who watches without the relay never has to do with any of this.
//!
//! How much each relay session sent comes from coturn's log, by `relay_meter`, a few seconds late. The
//! username of a credential begins with the key of its transmission, so a session is known by it even
//! after a restart of the server; what was counted is kept in a file. A day and a month are UTC's, as
//! the network's bill.
//!
//! When a quota is over, the pages that use the relay are told, and end; the host's program then stops
//! sending to them. For who does not obey, the ports still in use go into a file that the firewall
//! reads every 15 s (relay-stop.sh): coturn ends a session whose packets are refused.

use crate::{
    guard::{Place, unix_now, write_whole},
    record::{Record, date, day_of},
    relay_meter::Usage,
    rooms::SharedState,
    turn::TurnConfig,
};
use common::{IceServer, ServerToViewer};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

pub const GB: u64 = 1_000_000_000;
const TICK: Duration = Duration::from_secs(1);
/// Without news of the meter for this long, nobody counts: no new relay.
const STALE_SECS: u64 = 20;
/// How long a transmission of before a restart waits for its program to come back.
const RETURN_SECS: u64 = 600;
/// How long the relay of a transmission that ended still may: its two sides are closing it.
const END_SECS: u64 = 60;
/// How often the ledger is written while all that changes is how much was sent. What is lost in
/// between is counted again: it has how far each session was counted.
const KEEP_SECS: u64 = 5;
/// The firewall forgets the ports a minute after the last time it was told.
const STOPS_SECS: u64 = 20;
/// The least that is worth a line of the record: more than an allocation that was never used.
const WORTH_TELLING: u64 = 20_000;

/// In bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quotas {
    pub transmission: u64,
    pub address_day: u64,
    pub day: u64,
    /// From this much sent in the month by the whole machine, no new relay
    pub month: u64,
}

impl Default for Quotas {
    fn default() -> Self {
        Self {
            transmission: 4 * GB,
            address_day: 6 * GB,
            day: 9 * GB,
            month: 75 * GB,
        }
    }
}

/// Where the parts of it meet, all optional: without `usage` nothing is counted nor limited.
#[derive(Default, Debug, Clone)]
pub struct Files {
    /// The meter's directory
    pub usage: Option<PathBuf>,
    pub ledger: Option<PathBuf>,
    /// The ports for the firewall to stop
    pub stops: Option<PathBuf>,
    /// traffic-cutoff.sh's directory: what the whole machine sent in each month
    pub traffic: Option<PathBuf>,
}

/// What is kept across restarts.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
struct Ledger {
    /// Days since 1970-01-01
    day: i64,
    /// `2026-12`
    month: String,
    day_bytes: u64,
    /// The day's of transmissions free of the quotas: they take nothing from the others
    day_free: u64,
    month_bytes: u64,
    /// The day's, by the address of who transmits
    places: BTreeMap<String, u64>,
    transmissions: BTreeMap<String, Transmission>,
    /// How far each session was counted, by the meter's file and coturn's number
    counted: BTreeMap<String, BTreeMap<String, Counted>>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
struct Transmission {
    number: u32,
    place: String,
    bytes: u64,
    #[serde(default)]
    exempt: bool,
    /// Unix seconds
    #[serde(default)]
    ended: Option<u64>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
struct Counted {
    bytes: u64,
    viewer: Option<IpAddr>,
    /// Begun when there was no new relay to be had
    #[serde(default)]
    refused: bool,
    #[serde(default)]
    told: bool,
}

/// Why a transmission has no relay.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Over {
    Transmission,
    Address,
    Day,
}

impl Over {
    fn name(self) -> &'static str {
        match self {
            Self::Transmission => "transmission",
            Self::Address => "address",
            Self::Day => "day",
        }
    }
}

impl Ledger {
    fn over(&self, key: &str, quotas: &Quotas) -> Option<Over> {
        let one = self.transmissions.get(key)?;
        if one.exempt {
            None
        } else if one.bytes >= quotas.transmission {
            Some(Over::Transmission)
        } else if self.places.get(&one.place).copied().unwrap_or(0) >= quotas.address_day {
            Some(Over::Address)
        } else if self.day_bytes >= quotas.day {
            Some(Over::Day)
        } else {
            None
        }
    }
}

#[derive(Default)]
struct Inner {
    ledger: Ledger,
    /// As it is in the file, and since when. Zero: to be written now
    kept: Ledger,
    kept_at: u64,
    /// The latest news of the meter
    beat: u64,
    /// What the whole machine sent this month
    machine: Option<u64>,
    /// Until when the transmissions of before a restart are waited for
    waits: u64,
    /// Whose credential it was, by its random part, until its session is seen
    viewers: HashMap<String, (IpAddr, u64)>,
    /// The transmissions of rooms made since the server started
    mine: HashSet<String>,
    /// Those whose pages were told that it is over
    told: HashSet<String>,
    stops: BTreeSet<u16>,
    stops_at: u64,
    /// What was said to the journal, and lasts: each trouble once
    troubles: BTreeSet<&'static str>,
    swept: u64,
}

/// A room, as the relay sees it.
pub struct Live {
    pub key: String,
    pub from: IpAddr,
}

/// What a viewer gets for its connection.
#[derive(Debug, PartialEq)]
pub struct Given {
    pub servers: Vec<IceServer>,
    /// There is a relay, but not for it now
    pub over: bool,
}

/// Its lock may be taken with the rooms' held, never the other way round.
pub struct Relay {
    turn: Option<TurnConfig>,
    quotas: Quotas,
    files: Files,
    pub record: Record,
    inner: Mutex<Inner>,
}

impl Relay {
    pub fn new(turn: Option<TurnConfig>, quotas: Quotas, files: Files, record: Record) -> Self {
        Self::new_at(turn, quotas, files, record, unix_now())
    }

    fn new_at(
        turn: Option<TurnConfig>,
        quotas: Quotas,
        files: Files,
        record: Record,
        now: u64,
    ) -> Self {
        let ledger = files.ledger.as_deref().map(read_ledger).unwrap_or_default();
        let inner = Inner {
            kept: ledger.clone(),
            ledger,
            waits: now + RETURN_SECS,
            ..Inner::default()
        };
        let relay = Self {
            turn,
            quotas,
            files,
            record,
            inner: Mutex::new(inner),
        };
        relay.count(&[], &relay.read(now), now);
        relay
    }

    /// Without TURN, quotas or a record.
    #[cfg(test)]
    pub fn none() -> Self {
        let record = Record::new(None, 1);
        Self::new(None, Quotas::default(), Files::default(), record)
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A room was made: the key of its transmission. When the server starts again, a program makes
    /// another room for the transmission it has, and what that one had used goes on with it.
    pub fn made(&self, number: u32, from: IpAddr) -> String {
        self.made_at(number, from, unix_now())
    }

    fn made_at(&self, number: u32, from: IpAddr, now: u64) -> String {
        let place = Place::of(from).to_string();
        let mut inner = self.inner();
        let inner = &mut *inner;
        let waiting = inner.ledger.transmissions.iter().filter(|(key, t)| {
            now < inner.waits && t.ended.is_none() && t.place == place && !inner.mine.contains(*key)
        });
        let before = waiting.max_by_key(|(_, t)| t.bytes);
        let before = before.map(|(key, _)| key.clone());
        let again = if before.is_some() {
            " again (the server had stopped)"
        } else {
            ""
        };
        let key = before.unwrap_or_else(random);
        let transmission = inner.ledger.transmissions.entry(key.clone()).or_default();
        transmission.number = number;
        transmission.place = place;
        inner.mine.insert(key.clone());
        inner.kept_at = 0;
        let from = from.to_canonical();
        let text = format!("room={number} made ip={from}{again}");
        self.record.write(&text, false);
        key
    }

    /// For a viewer that is about to be called. None without TURN.
    pub fn give(&self, key: &str, viewer: IpAddr) -> Option<Given> {
        self.give_at(key, viewer, unix_now())
    }

    fn give_at(&self, key: &str, viewer: IpAddr, now: u64) -> Option<Given> {
        let turn = self.turn.as_ref()?;
        let mut inner = self.inner();
        if self.files.usage.is_some() {
            let ledger = &inner.ledger;
            let free = ledger.transmissions.get(key).is_some_and(|t| t.exempt);
            let counted = now <= inner.beat + STALE_SECS;
            let none_new = !free && self.month_sent(&inner) >= self.quotas.month;
            if !counted || none_new || ledger.over(key, &self.quotas).is_some() {
                return Some(Given {
                    servers: turn.stun_only(),
                    over: true,
                });
            }
        }
        let random = random();
        let servers = turn.ice_servers(now, &format!("{key}.{random}"));
        inner.viewers.insert(random, (viewer.to_canonical(), now));
        Some(Given {
            servers,
            over: false,
        })
    }

    /// No quota for it until it ends.
    pub fn exempt(&self, key: &str) -> Result<(), String> {
        let mut inner = self.inner();
        let one = inner.ledger.transmissions.get_mut(key);
        let one = one.ok_or("that room is ending")?;
        one.exempt = true;
        let text = format!("room={} free of the relay quotas", one.number);
        self.record.write(&text, false);
        inner.told.remove(key);
        self.keep(&mut inner, unix_now())
    }

    /// What a transmission used, and whether it is free of the quotas.
    pub fn of(&self, key: &str) -> (u64, bool) {
        let inner = self.inner();
        let one = inner.ledger.transmissions.get(key);
        one.map_or((0, false), |t| (t.bytes, t.exempt))
    }

    pub fn has_turn(&self) -> bool {
        self.turn.is_some()
    }

    pub fn counts(&self) -> bool {
        self.files.usage.is_some()
    }

    /// What the machine sent this month, or the relay alone if nobody says.
    fn month_sent(&self, inner: &Inner) -> u64 {
        let relay = inner.ledger.month_bytes;
        inner.machine.unwrap_or(0).max(relay)
    }

    /// For the administrator.
    pub fn summary(&self) -> String {
        let now = unix_now();
        let inner = self.inner();
        let (ledger, quotas) = (&inner.ledger, &self.quotas);
        let mut text = String::new();
        if !self.has_turn() {
            return "there is no relay here".to_owned();
        }
        if !self.counts() {
            return "the relay is not counted here, and has no quotas".to_owned();
        }
        let _ = write!(
            text,
            "today, UTC:  {} of {} GB, by every room",
            gb(ledger.day_bytes),
            gb(quotas.day)
        );
        if ledger.day_free > 0 {
            let _ = write!(
                text,
                "\n             {} GB more by rooms free of the quotas",
                gb(ledger.day_free)
            );
        }
        let _ = write!(
            text,
            "\nthis month:  {} of {} GB, by the whole machine; no new relay from there on\n             \
             {} GB of them by the relay",
            gb(self.month_sent(&inner)),
            gb(quotas.month),
            gb(ledger.month_bytes)
        );
        if now > inner.beat + STALE_SECS {
            text.push_str("\nWARNING: coturn is stopped, or not counted: nobody gets a relay");
        }
        let open = ledger.transmissions.iter();
        let mut open: Vec<_> = open
            .filter(|(_, t)| t.ended.is_none() && t.bytes > 0)
            .collect();
        open.sort_by_key(|(_, t)| std::cmp::Reverse(t.bytes));
        for (key, t) in open {
            let over = match ledger.over(key, quotas) {
                _ if t.exempt => ", free of the quotas".to_owned(),
                Some(over) => format!(", over: {}", over.name()),
                None => String::new(),
            };
            let _ = write!(
                text,
                "\nroom {:<8} {} of {} GB{over}",
                t.number,
                gb(t.bytes),
                gb(quotas.transmission)
            );
        }
        let mut places: Vec<_> = ledger.places.iter().collect();
        places.sort_by_key(|(_, bytes)| std::cmp::Reverse(**bytes));
        for (place, bytes) in places.iter().take(20) {
            let _ = write!(
                text,
                "\nfrom {place}, today: {} of {} GB",
                gb(**bytes),
                gb(quotas.address_day)
            );
        }
        text
    }

    /// The meter's files, by name, and what the machine sent. None: a trouble of the moment.
    fn read(&self, now: u64) -> News {
        let mut news = News::default();
        if let Some(directory) = &self.files.traffic {
            let file = directory.join(month_of(now));
            let text = std::fs::read_to_string(file).unwrap_or_default();
            news.machine = text.split_whitespace().nth(1).and_then(|n| n.parse().ok());
        }
        let Some(directory) = &self.files.usage else {
            return news;
        };
        let Ok(entries) = std::fs::read_dir(directory) else {
            return news;
        };
        let mut all = BTreeMap::new();
        for entry in entries {
            let Ok(entry) = entry else { return news };
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(name) = name.strip_suffix(".json") else {
                continue;
            };
            let text = std::fs::read(entry.path());
            let usage = text.ok().and_then(|t| serde_json::from_slice(&t).ok());
            all.insert(name.to_owned(), usage);
        }
        news.usage = Some(all);
        news
    }

    /// Counts what is new, and says which transmissions are over since the last time.
    fn count(&self, live: &[Live], news: &News, now: u64) -> Vec<String> {
        let mut inner = self.inner();
        let inner = &mut *inner;
        inner.machine = news.machine;
        let (day, month) = (day_of(now), month_of(now));
        if inner.ledger.day != day {
            inner.ledger.day = day;
            inner.ledger.day_bytes = 0;
            inner.ledger.day_free = 0;
            inner.ledger.places.clear();
        }
        if inner.ledger.month != month {
            inner.ledger.month = month;
            inner.ledger.month_bytes = 0;
        }
        self.see_rooms(inner, live, now);
        let none_new = self.month_sent(inner) >= self.quotas.month;
        let mut open = Vec::new();
        if let Some(usage) = &news.usage {
            inner
                .ledger
                .counted
                .retain(|name, _| usage.contains_key(name));
            for (name, usage) in usage {
                // One that cannot be read now is counted when it can
                let Some(usage) = usage else { continue };
                inner.beat = inner.beat.max(usage.beat);
                let running = now <= usage.beat + STALE_SECS;
                if running {
                    open.extend(usage.strays.iter().map(|port| (*port, None)));
                }
                let before = inner.ledger.counted.remove(name).unwrap_or_default();
                let mut counted = BTreeMap::new();
                for (id, session) in &usage.sessions {
                    let user = session.user.split_once(':').map_or("", |(_, id)| id);
                    let (key, random) = user.split_once('.').unwrap_or((user, ""));
                    let mut one = before.get(id).cloned().unwrap_or_else(|| Counted {
                        viewer: inner.viewers.get(random).map(|(ip, _)| *ip),
                        refused: none_new
                            && !(inner.ledger.transmissions.get(key)).is_some_and(|t| t.exempt),
                        ..Counted::default()
                    });
                    let more = session.bytes.saturating_sub(one.bytes);
                    one.bytes = one.bytes.max(session.bytes);
                    add(&mut inner.ledger, key, more);
                    if session.ended.is_some() && !one.told && one.bytes >= WORTH_TELLING {
                        one.told = true;
                        self.tell_session(&inner.ledger, key, &one);
                    }
                    if running && let Some(port) = session.port {
                        open.push((port, Some((key.to_owned(), one.refused))));
                    }
                    counted.insert(id.clone(), one);
                }
                inner.ledger.counted.insert(name.clone(), counted);
            }
        }
        inner.viewers.retain(|_, (_, at)| *at + RETURN_SECS > now);
        inner.stops = open
            .into_iter()
            .filter(|(_, whose)| match whose {
                None => true,
                Some((key, refused)) => {
                    let ledger = &inner.ledger;
                    let one = ledger.transmissions.get(key);
                    *refused
                        || one.is_none_or(|t| t.ended.is_some_and(|at| at + END_SECS <= now))
                        || ledger.over(key, &self.quotas).is_some()
                }
            })
            .map(|(port, _)| port)
            .collect();

        let mut news = Vec::new();
        for Live { key, .. } in live {
            match inner.ledger.over(key, &self.quotas) {
                None => {
                    inner.told.remove(key);
                }
                Some(over) => {
                    if inner.told.insert(key.clone()) {
                        news.push(key.clone());
                        let number = inner.ledger.transmissions[key].number;
                        let text = format!("room={number} relay over: {}", over.name());
                        self.record.write(&text, false);
                    }
                }
            }
        }
        news
    }

    /// Which transmissions go on, and from where.
    fn see_rooms(&self, inner: &mut Inner, live: &[Live], now: u64) {
        let live: HashMap<&str, IpAddr> = live.iter().map(|l| (l.key.as_str(), l.from)).collect();
        for (key, one) in &mut inner.ledger.transmissions {
            if one.ended.is_some() {
                continue;
            }
            if let Some(from) = live.get(key.as_str()) {
                let place = Place::of(*from).to_string();
                if one.place != place {
                    let text = format!("room={} now from ip={}", one.number, from.to_canonical());
                    self.record.write(&text, false);
                    one.place = place;
                }
            } else if inner.mine.contains(key) || now >= inner.waits {
                one.ended = Some(now);
                let text = format!("room={} ended relay_bytes={}", one.number, one.bytes);
                self.record.write(&text, false);
            }
        }
        let ledger = &mut inner.ledger;
        ledger
            .transmissions
            .retain(|_, t| t.ended.is_none_or(|at| at + 86_400 > now));
        inner
            .mine
            .retain(|key| ledger.transmissions.contains_key(key));
        inner
            .told
            .retain(|key| ledger.transmissions.contains_key(key));
    }

    fn tell_session(&self, ledger: &Ledger, key: &str, one: &Counted) {
        let number = ledger.transmissions.get(key);
        let number = number.map_or("?".to_owned(), |t| t.number.to_string());
        let viewer = one.viewer.map_or("?".to_owned(), |ip| ip.to_string());
        let bytes = one.bytes;
        let text = format!("room={number} relayed viewer_ip={viewer} bytes={bytes}");
        self.record.write(&text, true);
    }

    /// Writes what changed: the ledger, and the ports to stop.
    fn write(&self, now: u64) {
        let mut inner = self.inner();
        if inner.ledger != inner.kept && now.abs_diff(inner.kept_at) >= KEEP_SECS {
            let done = self.keep(&mut inner, now);
            say(
                &mut inner,
                done.is_err(),
                "the relay's count cannot be written",
            );
        }
        if let Some(file) = &self.files.stops {
            let text: String = inner.stops.iter().map(|port| format!("{port}\n")).collect();
            let same = std::fs::read_to_string(file).is_ok_and(|before| before == text);
            if !same || now.abs_diff(inner.stops_at) >= STOPS_SECS {
                let done = write_whole(file, &text, 0o600);
                if done.is_ok() {
                    inner.stops_at = now;
                }
                say(
                    &mut inner,
                    done.is_err(),
                    "the ports to stop cannot be written",
                );
            }
        }
        let blind = self.has_turn() && self.counts() && now > inner.beat + STALE_SECS;
        say(
            &mut inner,
            blind,
            "coturn is stopped, or not counted: no relay is given",
        );
        if now.abs_diff(inner.swept) >= 3600 {
            inner.swept = now;
            self.record.sweep();
        }
    }

    fn keep(&self, inner: &mut Inner, now: u64) -> Result<(), String> {
        inner.kept_at = now;
        let Some(file) = &self.files.ledger else {
            return Ok(());
        };
        let text = serde_json::to_string(&inner.ledger).map_err(|e| e.to_string())?;
        write_whole(file, &text, 0o600).map_err(|e| format!("{}: {e}", file.display()))?;
        inner.kept = inner.ledger.clone();
        Ok(())
    }

    /// Once a second.
    fn tick(&self, state: &SharedState) {
        let now = unix_now();
        let news = self.read(now);
        {
            // .lock in
            let rooms = state.lock().unwrap();
            let live: Vec<Live> = rooms
                .0
                .values()
                .map(|room| Live {
                    key: room.relay.clone(),
                    from: room.host.as_ref().map_or(room.maker, |host| host.ip),
                })
                .collect();
            let over = self.count(&live, &news, now);
            for room in rooms.0.values().filter(|room| over.contains(&room.relay)) {
                for viewer in room.viewers.values() {
                    let _ = viewer.sender.try_send(ServerToViewer::RelayOver);
                }
            }
        } // .lock out
        self.write(now);
    }

    /// The last count, when the server stops.
    pub fn stop(&self) {
        let _ = self.keep(&mut self.inner(), unix_now());
    }
}

pub async fn run(relay: Arc<Relay>, state: SharedState) {
    let mut timer = tokio::time::interval(TICK);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        relay.tick(&state);
    }
}

/// What a tick reads.
#[derive(Default)]
struct News {
    machine: Option<u64>,
    /// None: the directory cannot be read. A file: None if it cannot
    usage: Option<BTreeMap<String, Option<Usage>>>,
}

fn add(ledger: &mut Ledger, key: &str, bytes: u64) {
    if bytes == 0 {
        return;
    }
    ledger.month_bytes += bytes;
    if let Some(one) = ledger.transmissions.get_mut(key) {
        one.bytes += bytes;
        if one.exempt {
            ledger.day_free += bytes;
            return;
        }
        *ledger.places.entry(one.place.clone()).or_default() += bytes;
    }
    ledger.day_bytes += bytes;
}

/// Each trouble once, not at every tick.
fn say(inner: &mut Inner, there: bool, trouble: &'static str) {
    if !there {
        inner.troubles.remove(trouble);
    } else if inner.troubles.insert(trouble) {
        eprintln!("signaling-server: WARNING: {trouble}");
    }
}

/// 16 characters that nobody can guess.
fn random() -> String {
    let all = uuid::Uuid::new_v4().simple().to_string();
    // Without the digits that are the same in every one (the version and the variant)
    format!("{}{}", &all[..8], &all[24..])
}

fn month_of(unix: u64) -> String {
    let mut text = date(day_of(unix));
    text.truncate("2026-12".len());
    text
}

fn gb(bytes: u64) -> String {
    let text = format!("{:.2}", bytes as f64 / GB as f64);
    text.strip_suffix(".00").unwrap_or(&text).to_owned()
}

/// One that cannot be read must not keep the server down: it is set aside and told.
fn read_ledger(file: &Path) -> Ledger {
    match std::fs::read(file) {
        Ok(text) => serde_json::from_slice(&text).unwrap_or_else(|_| {
            let _ = std::fs::rename(file, file.with_extension("broken"));
            eprintln!(
                "signaling-server: WARNING: the relay's count in {} cannot be read: starting \
                 from zero (set aside as .broken)",
                file.display()
            );
            Ledger::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ledger::default(),
        Err(e) => {
            eprintln!(
                "signaling-server: WARNING: the relay's count in {}: {e}",
                file.display()
            );
            Ledger::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay_meter::Session;
    use std::ffi::OsStr;

    const DAY: u64 = 86_400;
    /// 2026-12-30, 12:00 UTC
    const NOON: u64 = 1_798_632_000;
    const HOME: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    const AWAY: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2));
    const VIEWER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 9));

    /// The relay, coturn's meter, and the machine's count.
    struct Bench {
        dir: PathBuf,
        relay: Relay,
        usage: Usage,
        /// The name of coturn's file
        coturn: &'static str,
        live: Vec<Live>,
        now: u64,
        next: u32,
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn relay_in(dir: &Path, now: u64) -> Relay {
        let turn = TurnConfig::load(
            Some(OsStr::new("turn-shared-secret-for-tests-0123456789")),
            None,
            Some(OsStr::new("turn:203.0.113.7:3478")),
            None,
        );
        let files = Files {
            usage: Some(dir.join("usage")),
            ledger: Some(dir.join("ledger")),
            stops: Some(dir.join("stops")),
            traffic: Some(dir.join("traffic")),
        };
        let record = Record::new(Some(dir.join("record")), 100);
        Relay::new_at(turn.unwrap(), Quotas::default(), files, record, now)
    }

    impl Bench {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("relay-{}", uuid::Uuid::new_v4()));
            for name in ["usage", "traffic", "record"] {
                std::fs::create_dir_all(dir.join(name)).unwrap();
            }
            let relay = relay_in(&dir, NOON);
            let mut bench = Self {
                dir,
                relay,
                usage: Usage::default(),
                coturn: "one",
                live: Vec::new(),
                now: NOON,
                next: 0,
            };
            bench.tick();
            bench
        }

        /// A second goes by: what the pages are told.
        fn tick(&mut self) -> Vec<String> {
            self.now += 1;
            self.usage.beat = self.now;
            self.look()
        }

        fn look(&mut self) -> Vec<String> {
            let file = self.dir.join(format!("usage/{}.json", self.coturn));
            std::fs::write(file, serde_json::to_string(&self.usage).unwrap()).unwrap();
            let over = self
                .relay
                .count(&self.live, &self.relay.read(self.now), self.now);
            self.relay.write(self.now);
            over
        }

        fn room(&mut self, from: IpAddr) -> String {
            self.next += 1;
            let key = self.relay.made_at(self.next, from, self.now);
            let from = from.to_owned();
            self.live.push(Live {
                key: key.clone(),
                from,
            });
            key
        }

        fn close(&mut self, key: &str) {
            self.live.retain(|live| live.key != key);
        }

        fn may(&self, key: &str) -> bool {
            !self.relay.give_at(key, VIEWER, self.now).unwrap().over
        }

        /// A session with a new credential, or None if there is none to be had.
        fn session(&mut self, key: &str) -> Option<String> {
            let given = self.relay.give_at(key, VIEWER, self.now).unwrap();
            let user = given.servers.first()?.username.clone()?;
            let id = format!("{:018}", self.usage.sessions.len() + 1);
            let session = Session {
                user,
                port: Some(49_160 + self.usage.sessions.len() as u16),
                ..Session::default()
            };
            self.usage.sessions.insert(id.clone(), session);
            Some(id)
        }

        fn sends(&mut self, id: &str, bytes: u64) {
            self.usage.sessions.get_mut(id).unwrap().bytes += bytes;
        }

        fn ends(&mut self, id: &str) {
            let session = self.usage.sessions.get_mut(id).unwrap();
            (session.port, session.ended) = (None, Some(self.now));
        }

        fn stops(&self) -> String {
            let text = std::fs::read_to_string(self.dir.join("stops")).unwrap();
            text.replace('\n', " ").trim().to_owned()
        }

        fn machine_sent(&self, month: &str, bytes: u64) {
            let file = self.dir.join("traffic").join(month);
            std::fs::write(file, format!("123 {bytes}\n")).unwrap();
        }

        fn restart(&mut self) {
            self.relay.keep(&mut self.relay.inner(), self.now).unwrap();
            self.relay = relay_in(&self.dir, self.now);
            self.live.clear();
        }

        fn record(&self) -> String {
            let mut days: Vec<_> = std::fs::read_dir(self.dir.join("record"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            days.sort();
            let all = days.iter().map(|day| std::fs::read_to_string(day).unwrap());
            all.collect()
        }
    }

    #[test]
    fn test_a_transmission_has_4_gb_and_the_others_theirs() {
        let mut b = Bench::new();
        let (one, other) = (b.room(HOME), b.room(HOME));
        let (a, c) = (b.session(&one).unwrap(), b.session(&other).unwrap());
        b.sends(&a, 4 * GB - 1);
        assert!(b.tick().is_empty());
        assert!(b.may(&one) && b.stops().is_empty());
        b.sends(&a, 1);
        assert_eq!(b.tick(), std::slice::from_ref(&one));
        // Told once; the port is for the firewall if its page does not end; no new one
        assert!(b.tick().is_empty());
        assert_eq!(b.stops(), "49160");
        assert!(!b.may(&one) && b.may(&other));
        assert!(b.session(&one).is_none());
        b.ends(&a);
        b.sends(&c, 1000);
        assert!(b.tick().is_empty());
        assert_eq!(b.stops(), "");
        assert_eq!(b.relay.of(&one), (4 * GB, false));
    }

    #[test]
    fn test_an_address_has_6_gb_a_day_over_all_its_transmissions() {
        let mut b = Bench::new();
        let mut keys = Vec::new();
        for _ in 0..2 {
            let key = b.room(HOME);
            let id = b.session(&key).unwrap();
            b.sends(&id, 3 * GB);
            keys.push(key);
        }
        let away = b.room(AWAY);
        let mut told = b.tick();
        told.sort();
        keys.sort();
        assert_eq!(told, keys);
        let new = b.room(HOME);
        assert!(!b.may(&new) && b.may(&away));
        // The day turns, at 0 h UTC
        b.now = NOON + DAY / 2 - 2;
        b.tick();
        assert!(!b.may(&new));
        b.tick();
        assert!(b.may(&new) && b.may(&keys[0]));
        assert_eq!(b.stops(), "");
        // An IPv6 address counts by its /64, and one that moves counts where it is
        let v6 = |last| IpAddr::from([0x2001, 0xdb8, 1, 2, 0, 0, 0, last]);
        let (x, y) = (b.room(v6(1)), b.room(v6(2)));
        let id = b.session(&x).unwrap();
        b.sends(&id, 3 * GB);
        b.tick();
        let id = b.session(&y).unwrap();
        b.sends(&id, 3 * GB);
        assert_eq!(b.tick().len(), 2);
    }

    #[test]
    fn test_9_gb_a_day_in_all_and_a_free_room_is_out_of_it() {
        let mut b = Bench::new();
        let mine = b.room(HOME);
        b.relay.exempt(&mine).unwrap();
        let id = b.session(&mine).unwrap();
        b.sends(&id, 50 * GB);
        assert!(b.tick().is_empty());
        assert_eq!(b.relay.of(&mine), (50 * GB, true));
        let mut rooms = Vec::new();
        for n in 0..3 {
            let key = b.room(IpAddr::from([192, 0, 2, 10 + n]));
            assert!(b.may(&key));
            let id = b.session(&key).unwrap();
            b.sends(&id, 3 * GB);
            rooms.push(key);
        }
        assert_eq!(b.tick().len(), 3);
        let new = b.room(AWAY);
        assert!(!b.may(&new) && b.may(&mine));
        assert_eq!(b.stops(), "49161 49162 49163");
        let text = b.relay.summary();
        for part in [
            "9 of 9 GB",
            "50 GB more",
            "59 GB of them",
            "over: day",
            "free of",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // Freed in the middle, it has the relay again; closed, it is free no more
        b.relay.exempt(&new).unwrap();
        assert!(b.may(&new));
        b.close(&mine);
        b.tick();
        let again = b.room(HOME);
        assert_ne!(again, mine);
        assert!(!b.may(&again));
    }

    #[test]
    fn test_at_75_gb_no_new_relay_and_those_there_go_on() {
        let mut b = Bench::new();
        let (key, free) = (b.room(HOME), b.room(AWAY));
        b.relay.exempt(&free).unwrap();
        let old = b.session(&key).unwrap();
        // A credential given before, used after
        let late = b.session(&key).unwrap();
        let session = b.usage.sessions.remove(&late).unwrap();
        b.machine_sent("2026-12", 75 * GB - 1);
        b.tick();
        assert!(b.may(&key));
        b.machine_sent("2026-12", 75 * GB);
        b.sends(&old, GB);
        assert!(b.tick().is_empty());
        assert!(!b.may(&key) && b.may(&free));
        assert_eq!(b.stops(), "");
        b.usage.sessions.insert(late, session);
        b.tick();
        assert_eq!(b.stops(), "49161");
        // The month turns
        b.now = NOON + 2 * DAY - DAY / 2 - 1;
        b.tick();
        assert!(b.may(&key));
        assert_eq!(b.relay.inner().ledger.month, "2027-01");
        assert_eq!(b.relay.inner().ledger.month_bytes, 0);
    }

    #[test]
    fn test_a_restart_of_the_server_forgets_nothing_and_counts_nothing_twice() {
        let mut b = Bench::new();
        let key = b.room(HOME);
        let id = b.session(&key).unwrap();
        b.sends(&id, 3 * GB);
        b.tick();
        b.relay.exempt(&key).unwrap();
        let other = b.room(AWAY);
        let id2 = b.session(&other).unwrap();
        b.sends(&id2, 2 * GB);
        b.tick();
        b.restart();
        // What was sent meanwhile counts too, and the relay of who is coming back goes on
        b.sends(&id2, GB);
        b.tick();
        b.tick();
        assert_eq!(b.stops(), "");
        assert_eq!(b.relay.inner().ledger.day_bytes, 6 * GB);
        // The program makes another room: it is the same transmission
        assert_eq!(b.room(HOME), key);
        assert_eq!(b.room(AWAY), other);
        assert_eq!(b.relay.of(&key), (3 * GB, true));
        assert_eq!(b.relay.of(&other), (3 * GB, false));
        // And one more from there is another one
        let third = b.room(AWAY);
        assert_eq!(b.relay.of(&third), (0, false));
        b.sends(&id2, GB);
        assert_eq!(b.tick(), [other]);
    }

    #[test]
    fn test_who_does_not_come_back_after_a_restart_loses_the_relay() {
        let mut b = Bench::new();
        let key = b.room(HOME);
        b.session(&key).unwrap();
        b.tick();
        b.restart();
        b.now += RETURN_SECS;
        b.tick();
        assert_eq!(b.stops(), "");
        b.now += END_SECS;
        b.tick();
        assert_eq!(b.stops(), "49160");
        assert_ne!(b.room(HOME), key);
    }

    #[test]
    fn test_a_restart_of_coturn_begins_its_numbers_again_and_loses_nothing() {
        let mut b = Bench::new();
        let key = b.room(HOME);
        let id = b.session(&key).unwrap();
        b.sends(&id, GB);
        b.tick();
        // The last words of the one that stops, and the same number in the one that starts
        b.sends(&id, 5);
        b.ends(&id);
        b.look();
        b.coturn = "two";
        b.usage = Usage::default();
        assert_eq!(b.session(&key).unwrap(), id);
        b.sends(&id, 7);
        b.tick();
        b.tick();
        assert_eq!(b.relay.of(&key).0, GB + 12);
        // Its file goes a day later, and nothing is counted again
        std::fs::remove_file(b.dir.join("usage/one.json")).unwrap();
        b.tick();
        assert_eq!(b.relay.of(&key).0, GB + 12);
    }

    #[test]
    fn test_without_a_meter_nobody_gets_a_relay() {
        let mut b = Bench::new();
        let key = b.room(HOME);
        b.session(&key).unwrap();
        b.usage.strays.insert(49_199);
        b.tick();
        assert!(b.may(&key));
        assert_eq!(b.stops(), "49199", "a port that nobody counts");
        // coturn stops: its file stays as it was
        b.now += STALE_SECS + 1;
        b.look();
        assert!(!b.may(&key));
        assert!(b.relay.summary().contains("WARNING"));
        assert_eq!(b.stops(), "", "its ports mean nothing now");
        b.tick();
        assert!(b.may(&key));
    }

    #[test]
    fn test_unknown_and_ended_transmissions_have_their_ports_stopped() {
        let mut b = Bench::new();
        let key = b.room(HOME);
        let id = b.session(&key).unwrap();
        for (id, user) in [("8", "1700000000:check-10.0.0.1"), ("9", "no")] {
            let session = Session {
                user: user.to_owned(),
                port: Some(49_190),
                bytes: 100,
                ended: None,
            };
            b.usage.sessions.insert(id.to_owned(), session);
        }
        b.tick();
        assert_eq!(b.stops(), "49190");
        assert_eq!(b.relay.inner().ledger.day_bytes, 200);
        // Closed by its host or the administrator: a minute for its two sides to end
        b.sends(&id, GB);
        b.tick();
        b.close(&key);
        b.tick();
        assert_eq!(b.stops(), "49190");
        b.now += END_SECS;
        b.tick();
        assert_eq!(b.stops(), "49160 49190");
    }

    #[test]
    fn test_a_broken_count_is_set_aside() {
        let mut b = Bench::new();
        let key = b.room(HOME);
        let id = b.session(&key).unwrap();
        b.sends(&id, GB);
        b.tick();
        std::fs::write(b.dir.join("ledger"), "{\"day\":").unwrap();
        let relay = relay_in(&b.dir, b.now);
        assert!(b.dir.join("ledger.broken").exists());
        assert!(relay.inner().ledger.transmissions.is_empty());
    }

    #[test]
    fn test_the_record_has_addresses_and_bytes_and_no_key_nor_credential() {
        let mut b = Bench::new();
        let key = b.room(HOME);
        let given = b.relay.give_at(&key, VIEWER, b.now).unwrap();
        let id = b.session(&key).unwrap();
        b.tick();
        b.sends(&id, 4 * GB);
        b.tick();
        b.ends(&id);
        b.tick();
        b.close(&key);
        b.tick();
        let text = b.record();
        for part in [
            "room=1 made ip=192.0.2.1",
            "room=1 relay over: transmission",
            "room=1 relayed viewer_ip=192.0.2.9 bytes=4000000000",
            "room=1 ended relay_bytes=4000000000",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        let server = &given.servers[0];
        let username = server.username.as_deref().unwrap();
        let random = username.split_once('.').unwrap().1;
        for secret in [&key, random, server.credential.as_deref().unwrap()] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    #[test]
    fn test_without_quotas_or_turn() {
        assert_eq!(Relay::none().give("x", HOME), None);
        let b = Bench::new();
        let mut relay = relay_in(&b.dir, b.now);
        relay.files.usage = None;
        let key = relay.made(1, HOME);
        assert!(!relay.give(&key, VIEWER).unwrap().over);
        assert!(relay.summary().contains("not counted"));
    }
}
