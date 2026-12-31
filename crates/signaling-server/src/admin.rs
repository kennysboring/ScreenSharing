//! The administrator's orders: `signaling-server admin ...`, typed on the server itself, reach the
//! running one through a Unix socket, never the network. Only root: the socket is in a directory
//! closed to others, and the kernel says who is at the other end of each connection.
//!
//! The order goes as one line, a JSON array with the arguments; the answer is `ok` or `error` in a
//! line, and then the text to show. A room goes by its number: neither its link nor its id, the key
//! to it, is ever shown.

use crate::{
    guard::{Block, Guard, Place, unix_now},
    relay::{GB, Relay},
    rooms::{self, SharedState},
};
use std::{
    fmt::Write as _,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

/// Where the server listens for the orders. Without it, it takes none.
pub const ADMIN_SOCKET_ENV: &str = "SCREENSHARING_ADMIN_SOCKET";
/// Where the command looks for it without the variable: as in deploy/.
const DEFAULT_SOCKET: &str = "/run/screensharing/admin.sock";

const DEFAULT_BLOCK: u64 = 7 * 86_400;
const LONGEST_BLOCK: u64 = 365 * 86_400;
const LONGEST_ORDER: u64 = 4096;
const ORDER_TIMEOUT: Duration = Duration::from_secs(5);

const USAGE: &str = "\
usage: signaling-server admin COMMAND, as root
  rooms                                       the rooms there are
  close NUMBER                                closes a room, for good
  block ADDRESS [--for 7d] [--reason TEXT]    puts an address out and keeps it out: 30m, 12h, 7d...
  unblock ADDRESS
  blocks                                      the addresses that are out
  usage                                       what the relay sent, today and this month
  free NUMBER                                 no relay quota for a room, until it closes
An IPv6 address stands for its /64.";

#[derive(Debug, PartialEq)]
enum Order {
    Rooms,
    Close(u32),
    Block {
        place: Place,
        secs: u64,
        reason: String,
    },
    Unblock(Place),
    Blocks,
    Usage,
    Free(u32),
}

fn parse(args: &[String]) -> Result<Order, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let address = |text: &str| {
        Place::parse(text).ok_or_else(|| format!("{text:?} is not an address like 192.0.2.1"))
    };
    let room = |number: &str| {
        number
            .parse()
            .map_err(|_| format!("{number:?} is not a room's number, as `rooms` shows it"))
    };
    match args[..] {
        ["usage"] => Ok(Order::Usage),
        ["free", number] => room(number).map(Order::Free),
        ["rooms"] => Ok(Order::Rooms),
        ["blocks"] => Ok(Order::Blocks),
        ["close", number] => room(number).map(Order::Close),
        ["unblock", from] => Ok(Order::Unblock(address(from)?)),
        ["block", from, ref options @ ..] => {
            let place = address(from)?;
            if ["127.0.0.1", "::1"]
                .map(Place::parse)
                .contains(&Some(place))
            {
                return Err("that is this machine".to_owned());
            }
            let (mut secs, mut reason) = (DEFAULT_BLOCK, String::new());
            let mut options = options.iter();
            while let Some(option) = options.next() {
                let value = options.next().ok_or(USAGE)?;
                match *option {
                    "--for" => secs = duration(value)?,
                    // On one line of the file, and nothing that moves the terminal's cursor
                    "--reason" => {
                        reason = value
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(200)
                            .collect();
                    }
                    _ => return Err(USAGE.to_owned()),
                }
            }
            Ok(Order::Block {
                place,
                secs,
                reason,
            })
        }
        _ => Err(USAGE.to_owned()),
    }
}

fn duration(text: &str) -> Result<u64, String> {
    let units = [('m', 60), ('h', 3600), ('d', 86_400)];
    let secs = units.iter().find_map(|(unit, secs)| {
        let count: u64 = text.strip_suffix(*unit)?.parse().ok()?;
        count.checked_mul(*secs)
    });
    secs.filter(|secs| (60..=LONGEST_BLOCK).contains(secs))
        .ok_or_else(|| format!("{text:?} is not a time like 30m, 12h or 7d (365d at most)"))
}

/// As `duration` reads it, with the two largest units.
fn in_words(secs: u64) -> String {
    let (days, hours, minutes) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h"),
    }
}

/// What the orders act on.
#[derive(Clone)]
pub struct Admin {
    pub state: SharedState,
    pub guard: Arc<Guard>,
    pub relay: Arc<Relay>,
}

impl Admin {
    /// The order in `args`: the text to show, or what went wrong.
    pub fn give(&self, args: &[String]) -> Result<String, String> {
        self.obey(parse(args)?)
    }

    fn obey(&self, order: Order) -> Result<String, String> {
        match order {
            Order::Rooms => Ok(self.rooms()),
            Order::Blocks => Ok(self.blocks()),
            Order::Usage => Ok(self.relay.summary()),
            Order::Free(number) => {
                let key = {
                    // .lock in
                    let all = self.state.lock().unwrap();
                    let mut rooms = all.0.values();
                    let room = rooms.find(|room| room.number == number);
                    room.map(|room| room.relay.clone())
                }; // .lock out
                let key = key.ok_or_else(|| format!("there is no room {number}"))?;
                let text = format!(
                    "room {number} has no relay quota until it closes; the month's cutoff still counts"
                );
                Ok(told(text, self.relay.exempt(&key)))
            }
            Order::Close(number) => {
                let (ended, kept) = self.end(|room| room.number == number);
                if ended == 0 {
                    return Err(format!("there is no room {number}"));
                }
                Ok(told(format!("room {number} closed"), kept))
            }
            Order::Block {
                place,
                secs,
                reason,
            } => {
                let until = unix_now().saturating_add(secs);
                let kept = self.guard.block(Block {
                    place,
                    until,
                    reason,
                });
                let (rooms, marked) = self.end(|room| room.is_from(place));
                let viewers = self.put_out(place);
                let text = format!(
                    "{place} blocked for {}; rooms closed: {rooms}; viewers put out: {viewers}",
                    in_words(secs)
                );
                Ok(told(text, kept.and(marked)))
            }
            Order::Unblock(place) => match self.guard.unblock(place) {
                Ok(true) => Ok(format!("{place} unblocked")),
                Ok(false) => Err(format!("{place} was not blocked")),
                Err(why) => Ok(told(format!("{place} unblocked"), Err(why))),
            },
        }
    }

    /// Closes the rooms that `which` picks: how many, and whether that was written down.
    fn end(&self, which: impl Fn(&rooms::Room) -> bool) -> (usize, Result<(), String>) {
        // .lock in
        let mut all = self.state.lock().unwrap();
        let picked = all.0.iter().filter(|(_, room)| which(room));
        let ids: Vec<&str> = picked.map(|(id, _)| id.as_str()).collect();
        if ids.is_empty() {
            return (0, Ok(()));
        }
        // Before they go: what finds them gone asks the guard why
        let kept = self.guard.end_rooms(ids);
        (rooms::end_rooms(&mut all.0, which), kept)
    } // .lock out

    /// Puts out the viewers of an address, whoever's room they are in.
    fn put_out(&self, place: Place) -> usize {
        // .lock in
        let mut all = self.state.lock().unwrap();
        let mut count = 0;
        for room in all.0.values_mut() {
            let from_there = room.viewers.iter();
            let ids: Vec<_> = from_there
                .filter(|(_, viewer)| Place::of(viewer.ip) == place)
                .map(|(id, _)| *id)
                .collect();
            count += ids.len();
            for id in ids {
                rooms::put_out(room, id);
            }
        }
        count
    } // .lock out

    fn rooms(&self) -> String {
        // .lock in
        let all = self.state.lock().unwrap();
        let mut rooms: Vec<&rooms::Room> = all.0.values().collect();
        rooms.sort_by_key(|room| room.number);
        if rooms.is_empty() {
            return "no rooms".to_owned();
        }
        let mut text = format!(
            "{:<8}{:<10}{:<9}{:<15}FROM",
            "NUMBER", "TIME", "VIEWERS", "RELAY"
        );
        for room in rooms {
            let time = Instant::now().saturating_duration_since(room.created);
            let (from, away) = match &room.host {
                Some(host) => (host.ip, ""),
                None => (room.maker, "  (its host is away)"),
            };
            let (bytes, free) = self.relay.of(&room.relay);
            let relay = format!(
                "{:.2} GB{}",
                bytes as f64 / GB as f64,
                if free { " free" } else { "" }
            );
            let _ = write!(
                text,
                "\n{:<8}{:<10}{:<9}{relay:<15}{}{away}",
                room.number,
                in_words(time.as_secs()),
                room.viewers.len(),
                from.to_canonical()
            );
        }
        text
    } // .lock out

    fn blocks(&self) -> String {
        let blocks = self.guard.blocks();
        let mut text = String::new();
        if blocks.is_empty() {
            text.push_str("no blocks");
        } else {
            let _ = write!(text, "{:<44}{:<10}REASON", "ADDRESS", "LEFT");
        }
        let now = unix_now();
        for block in blocks {
            let left = in_words(block.until.saturating_sub(now));
            let place = block.place.to_string();
            let _ = write!(text, "\n{place:<44}{left:<10}{}", block.reason);
        }
        if !self.guard.keeps_blocks() {
            text.push_str("\n(kept only until the server stops: it has no directory for them)");
        }
        text
    }
}

fn told(text: String, kept: Result<(), String>) -> String {
    match kept {
        Ok(()) => text,
        Err(why) => format!(
            "{text}\nWARNING: it counts now, but could not be written down, and ends when the \
             server stops: {why}"
        ),
    }
}

/// Listens on `path`, which only its owner and root can reach.
pub fn listen(path: &Path) -> Result<UnixListener, String> {
    let failed = |e: std::io::Error| format!("{ADMIN_SOCKET_ENV} {}: {e}", path.display());
    // One left by a server that was killed
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(failed(e)),
        _ => {}
    }
    let listener = UnixListener::bind(path).map_err(failed)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(failed)?;
    Ok(listener)
}

/// Obeys whoever is root, for ever.
pub async fn serve(listener: UnixListener, admin: Admin) {
    serve_only(listener, admin, 0).await;
}

pub async fn serve_only(listener: UnixListener, admin: Admin, uid: u32) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // Out of descriptors, most likely
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        if stream.peer_cred().ok().map(|peer| peer.uid()) != Some(uid) {
            eprintln!("admin: refused an order that is not from root");
            continue;
        }
        let admin = admin.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(ORDER_TIMEOUT, answer(stream, &admin)).await;
        });
    }
}

async fn answer(mut stream: UnixStream, admin: &Admin) -> std::io::Result<()> {
    let mut order = Vec::new();
    // Until the other side has no more to say
    (&mut stream)
        .take(LONGEST_ORDER)
        .read_to_end(&mut order)
        .await?;
    let args: Result<Vec<String>, _> = serde_json::from_slice(&order);
    let answer = args
        .map_err(|_| USAGE.to_owned())
        .and_then(|args| admin.give(&args));
    let text = match answer {
        Ok(text) => format!("ok\n{text}"),
        Err(why) => format!("error\n{why}"),
    };
    stream.write_all(text.as_bytes()).await?;
    stream.shutdown().await
}

/// The command: gives the order and shows the answer. The error is for stderr.
pub async fn command(args: &[String]) -> Result<String, String> {
    let path = std::env::var_os(ADMIN_SOCKET_ENV);
    let path = path.map_or_else(|| PathBuf::from(DEFAULT_SOCKET), PathBuf::from);
    if args.is_empty() || ["-h", "--help", "help"].contains(&args[0].as_str()) {
        return Err(USAGE.to_owned());
    }
    let limit = 2 * ORDER_TIMEOUT;
    let asked = tokio::time::timeout(limit, ask(&path, args)).await;
    let answer = asked
        .map_err(|_| "the server did not answer".to_owned())?
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => "only root may do this (sudo)".to_owned(),
            _ => format!(
                "cannot reach the server at {}: {e} (is it running?)",
                path.display()
            ),
        })?;
    match answer.split_once('\n') {
        Some(("ok", text)) => Ok(text.to_owned()),
        Some(("error", why)) => Err(why.to_owned()),
        _ => Err("the server refused the order: only root may give one (sudo)".to_owned()),
    }
}

async fn ask(path: &Path, args: &[String]) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(path).await?;
    let order = serde_json::to_vec(args)?;
    // One that is refused is closed before this is over
    let _ = stream.write_all(&order).await;
    let _ = stream.shutdown().await;
    let mut answer = String::new();
    match stream.read_to_string(&mut answer).await {
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => Ok(String::new()),
        read => read.map(|_| answer),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(line: &str) -> Result<Order, String> {
        let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
        parse(&args)
    }

    #[test]
    fn test_orders_as_typed() {
        let place = |text| Place::parse(text).unwrap();
        let block = |from, secs, reason: &str| Order::Block {
            place: place(from),
            secs,
            reason: reason.to_owned(),
        };
        for (line, expected) in [
            ("rooms", Order::Rooms),
            ("blocks", Order::Blocks),
            ("usage", Order::Usage),
            ("free 41207", Order::Free(41_207)),
            ("close 41207", Order::Close(41_207)),
            ("unblock 192.0.2.1", Order::Unblock(place("192.0.2.1"))),
            ("block 192.0.2.1", block("192.0.2.1", 7 * 86_400, "")),
            ("block 192.0.2.1 --for 30m", block("192.0.2.1", 1800, "")),
            (
                "block 2001:db8:1:2::5 --reason spam --for 365d",
                block("2001:db8:1:2::/64", 365 * 86_400, "spam"),
            ),
        ] {
            assert_eq!(order(line), Ok(expected), "{line}");
        }
        for bad in [
            "",
            "close",
            "close x",
            "free",
            "free x",
            "block",
            "block 192.0.2.0/24",
            "block 192.0.2.1 --for",
            "block 192.0.2.1 --for 0m",
            "block 192.0.2.1 --for 366d",
            "block 192.0.2.1 --for 7",
            "block 192.0.2.1 --for 99999999999999999999d",
            "block 192.0.2.1 --forever yes",
            "block 127.0.0.1",
            "block ::1",
            "rooms now",
        ] {
            assert!(order(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_a_reason_stays_on_its_line() {
        let args = [
            "block",
            "192.0.2.1",
            "--reason",
            "a\nblock 9 9.9.9.9\u{1b}[2J",
        ];
        let Ok(Order::Block { reason, .. }) = parse(&args.map(str::to_owned)) else {
            panic!("an order");
        };
        assert_eq!(reason, "ablock 9 9.9.9.9[2J");
    }

    #[test]
    fn test_times_in_words() {
        for (secs, words) in [
            (0, "0m"),
            (61, "1m"),
            (3600, "1h 0m"),
            (7 * 86_400 - 1, "6d 23h"),
        ] {
            assert_eq!(in_words(secs), words);
        }
    }
}
