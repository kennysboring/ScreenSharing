//! The server's configuration, all from environment variables. Secrets have no default: the
//! room secret is required, TURN is optional. Defaults exist only for addresses and limits.
//!
//! | Variable | Meaning | Default |
//! |---|---|---|
//! | `SCREENSHARING_ROOM_SECRET` / `_FILE` | secret for POST /rooms (value, or a 0600 file) | required |
//! | `SCREENSHARING_OPEN` | `yes`: anybody makes a room, without the secret | no |
//! | `SCREENSHARING_MIN_VERSION` | the oldest program that makes one, like `0.2.0` | none (all) |
//! | `SCREENSHARING_TURN_SECRET` / `_FILE` | TURN REST secret, shared with coturn | none (STUN only) |
//! | `SCREENSHARING_TURN_URLS` | comma-separated `turn:` / `turns:` URLs | none |
//! | `SCREENSHARING_TLS_CERT`, `SCREENSHARING_TLS_KEY` | PEM certificate chain and key | none (plain HTTP) |
//! | `SCREENSHARING_ACME_WEBROOT` | certbot --webroot directory, served on the ACME address | none (closed) |
//! | `SCREENSHARING_HTTP_ADDR` | listen address without TLS | `0.0.0.0:3000` |
//! | `SCREENSHARING_HTTPS_ADDR` | listen address with TLS | `0.0.0.0:443` |
//! | `SCREENSHARING_ACME_ADDR` | listen address of the ACME challenge | `0.0.0.0:80` |
//! | `SCREENSHARING_ROOM_MAX_LIFETIME_SECS` | longest life of a room, 60..=604800 | 43200 |
//! | `SCREENSHARING_ADMIN_SOCKET` | Unix socket for `signaling-server admin` | none (no orders) |
//! | `SCREENSHARING_BLOCKS_FILE` | where the blocked addresses are kept | none (until it stops) |
//! | `SCREENSHARING_RELAY_USAGE_DIR` | where `relay-meter` says what the relay sent | none (no quotas) |
//! | `SCREENSHARING_RELAY_FILE` | where the relay's count is kept | none (until it stops) |
//! | `SCREENSHARING_RELAY_STOP_FILE` | the relay ports for the firewall to stop | none |
//! | `SCREENSHARING_TRAFFIC_DIR` | traffic-cutoff.sh's count of the month | none (the relay's own) |
//! | `SCREENSHARING_RECORD_DIR` | the 30-day record of who transmitted and watched | none (no record) |
//! | `SCREENSHARING_RECORD_MAX_MB` | its size in all, 1..=1000 | 100 |
//!
//! The relay's quotas, in GB of 10^9 bytes, 0.001..=1000:
//!
//! | Variable | Limits | Default |
//! |---|---|---|
//! | `SCREENSHARING_RELAY_GB_PER_ROOM` | a transmission | 4 |
//! | `SCREENSHARING_RELAY_GB_PER_IP` | the address of who transmits, in a day (UTC) | 6 |
//! | `SCREENSHARING_RELAY_GB_PER_DAY` | all, in a day (UTC) | 9 |
//! | `SCREENSHARING_RELAY_GB_PER_MONTH` | what the machine sent in the month, for new relay | 75 |
//!
//! And how many connections it has open at once, in 1..=[`MOST`]. Those that a credential may still
//! open count as open:
//!
//! | Variable | Limits | Default |
//! |---|---|---|
//! | `SCREENSHARING_RELAY_CONNECTIONS_PER_ROOM` | a transmission | 30 |
//! | `SCREENSHARING_RELAY_CONNECTIONS_PER_IP` | the address of who transmits | 30 |
//! | `SCREENSHARING_RELAY_CONNECTIONS_PER_VIEWER` | a credential: coturn's `user-quota` | 3 |
//!
//! The limits, all by client address (an IPv6 one counts by its /64) unless said otherwise. The
//! first ones are how many at once, in 1..=[`MOST`]; the others `BURST:COUNT/PERIOD`, so many at once
//! and then so many in each second (`s`), minute (`m`) or hour (`h`):
//!
//! | Variable | Limits | Default |
//! |---|---|---|
//! | `SCREENSHARING_MAX_CONNECTIONS_PER_IP` | open connections | 30 |
//! | `SCREENSHARING_MAX_CONNECTIONS` | open connections, in all | 1000 |
//! | `SCREENSHARING_MAX_ROOMS_PER_IP` | rooms | 3 |
//! | `SCREENSHARING_MAX_ROOMS` | rooms, in all | 30 |
//! | `SCREENSHARING_MAX_VIEWERS_PER_ROOM` | viewers of a room, from everywhere | 5 |
//! | `SCREENSHARING_MAX_VIEWERS_PER_IP` | viewers, in every room | 15 |
//! | `SCREENSHARING_RATE_ROOMS` | rooms made | `5:20/h` |
//! | `SCREENSHARING_RATE_JOINS_PER_ROOM` | viewers let into a room, from everywhere | `20:20/m` |
//! | `SCREENSHARING_RATE_JOINS` | viewers let into a room | `10:10/m` |
//! | `SCREENSHARING_RATE_RETURNS` | viewers back in a room after losing the connection | `30:30/m` |
//! | `SCREENSHARING_RATE_CONNECTIONS` | new connections | `120:120/m` |
//! | `SCREENSHARING_RATE_REQUESTS` | HTTP requests | `120:120/m` |
//! | `SCREENSHARING_RATE_PAGES` | viewer pages (uncompressed: 3) | `30:30/m` |
//! | `SCREENSHARING_RATE_HOST_MESSAGES` | messages of a host's WebSocket (4 KB each) | `300:20/s` |
//! | `SCREENSHARING_RATE_VIEWER_MESSAGES` | the same of a viewer's | `60:5/s` |

use crate::{
    admin::ADMIN_SOCKET_ENV,
    api::Entry,
    guard::{Limits, Rate},
    limits::{DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_CONNECTIONS_PER_IP},
    record,
    relay::{Files, GB, Quotas},
    rooms::{ROOM_MAX_LIFETIME_ENV, room_max_lifetime},
    tls::{ACME_WEBROOT_ENV, TLS_CERT_ENV, TLS_KEY_ENV, TlsPaths, tls_paths},
    turn::{TURN_SECRET_ENV, TURN_SECRET_FILE_ENV, TURN_URLS_ENV, TurnConfig},
};
use common::{
    Version,
    secret::{self, CREDENTIALS_DIRECTORY_ENV, ROOM_SECRET_ENV, ROOM_SECRET_FILE_ENV},
};
use std::{
    ffi::{OsStr, OsString},
    net::SocketAddr,
    path::PathBuf,
    time::Duration,
};

pub const HTTP_ADDR_ENV: &str = "SCREENSHARING_HTTP_ADDR";
pub const HTTPS_ADDR_ENV: &str = "SCREENSHARING_HTTPS_ADDR";
pub const ACME_ADDR_ENV: &str = "SCREENSHARING_ACME_ADDR";
pub const MAX_CONNECTIONS_PER_IP_ENV: &str = "SCREENSHARING_MAX_CONNECTIONS_PER_IP";
pub const MAX_CONNECTIONS_ENV: &str = "SCREENSHARING_MAX_CONNECTIONS";
pub const BLOCKS_FILE_ENV: &str = "SCREENSHARING_BLOCKS_FILE";
pub const RELAY_USAGE_ENV: &str = "SCREENSHARING_RELAY_USAGE_DIR";
const OPEN_ENV: &str = "SCREENSHARING_OPEN";
const MIN_VERSION_ENV: &str = "SCREENSHARING_MIN_VERSION";
const DEFAULT_HTTP_ADDR: &str = "0.0.0.0:3000";
const DEFAULT_HTTPS_ADDR: &str = "0.0.0.0:443";
const DEFAULT_ACME_ADDR: &str = "0.0.0.0:80";
/// The most that a limit on how many at once can be. The unit's LimitNOFILE is what bounds the
/// connections in the end.
const MOST: usize = 1000;

#[derive(Debug)]
pub struct Config {
    pub entry: Entry,
    pub turn: Option<TurnConfig>,
    pub tls: Option<TlsPaths>,
    pub acme_webroot: Option<PathBuf>,
    pub room_max_lifetime: Duration,
    pub http_addr: SocketAddr,
    pub https_addr: SocketAddr,
    pub acme_addr: SocketAddr,
    pub max_connections_per_ip: usize,
    pub max_connections: usize,
    pub limits: Limits,
    pub admin_socket: Option<PathBuf>,
    pub blocks_file: Option<PathBuf>,
    pub quotas: Quotas,
    pub relay_files: Files,
    pub record_directory: Option<PathBuf>,
    pub record_max_mb: u64,
}

impl Config {
    /// From the process environment.
    pub fn from_env() -> Result<Self, String> {
        Self::load(|name| std::env::var_os(name))
    }

    /// From `var`, which returns a variable's value (tests pass a map).
    pub fn load(var: impl Fn(&str) -> Option<OsString>) -> Result<Self, String> {
        let get = |name: &str| var(name);
        let credentials = get(CREDENTIALS_DIRECTORY_ENV);
        let secret = secret::load(
            get(ROOM_SECRET_ENV).as_deref(),
            get(ROOM_SECRET_FILE_ENV).as_deref(),
            credentials.as_deref(),
        )?;
        let entry = Entry {
            secret,
            // Nothing but the word: a mistake must not open it
            open: match get(OPEN_ENV) {
                None => false,
                Some(value) if value == "no" => false,
                Some(value) if value == "yes" => true,
                Some(_) => return Err(format!("{OPEN_ENV} must be yes or no")),
            },
            min_version: match get(MIN_VERSION_ENV) {
                None => None,
                Some(value) => Some(
                    value
                        .to_str()
                        .and_then(Version::parse)
                        .ok_or_else(|| format!("{MIN_VERSION_ENV} must be like 0.2.0"))?,
                ),
            },
        };
        let turn = TurnConfig::load(
            get(TURN_SECRET_ENV).as_deref(),
            get(TURN_SECRET_FILE_ENV).as_deref(),
            get(TURN_URLS_ENV).as_deref(),
            credentials.as_deref(),
        )?;
        let tls = tls_paths(get(TLS_CERT_ENV).as_deref(), get(TLS_KEY_ENV).as_deref())?;
        let acme_webroot = get(ACME_WEBROOT_ENV).map(PathBuf::from);
        if acme_webroot.is_some() && tls.is_none() {
            return Err(format!(
                "{ACME_WEBROOT_ENV} is only used with TLS ({TLS_CERT_ENV} and {TLS_KEY_ENV})"
            ));
        }
        let room_max_lifetime = room_max_lifetime(get(ROOM_MAX_LIFETIME_ENV).as_deref())?;
        let http_addr = addr(
            get(HTTP_ADDR_ENV).as_deref(),
            HTTP_ADDR_ENV,
            DEFAULT_HTTP_ADDR,
        )?;
        let https_addr = addr(
            get(HTTPS_ADDR_ENV).as_deref(),
            HTTPS_ADDR_ENV,
            DEFAULT_HTTPS_ADDR,
        )?;
        let acme_addr = addr(
            get(ACME_ADDR_ENV).as_deref(),
            ACME_ADDR_ENV,
            DEFAULT_ACME_ADDR,
        )?;
        if tls.is_some() && acme_webroot.is_some() && https_addr == acme_addr {
            return Err(format!("{HTTPS_ADDR_ENV} and {ACME_ADDR_ENV} must differ"));
        }
        let count = |name: &str, default: usize| match get(name) {
            None => Ok(default),
            Some(value) => value
                .to_str()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|n| (1..=MOST).contains(n))
                .ok_or_else(|| format!("{name} must be a whole number in 1..={MOST}")),
        };
        let rate = |name: &str, default: Rate| match get(name) {
            None => Ok(default),
            Some(value) => Rate::parse(&value).ok_or_else(|| {
                format!("{name} must be like 5:20/h: at once, then in each s, m or h")
            }),
        };
        let quota = |name: &str, default: u64| match get(name) {
            None => Ok(default),
            Some(value) => value
                .to_str()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|gb| (0.001..=1000.0).contains(gb))
                .map(|gb| (gb * GB as f64) as u64)
                .ok_or_else(|| format!("{name} must be a number of GB in 0.001..=1000")),
        };
        let default = Quotas::default();
        let quotas = Quotas {
            transmission: quota("SCREENSHARING_RELAY_GB_PER_ROOM", default.transmission)?,
            address_day: quota("SCREENSHARING_RELAY_GB_PER_IP", default.address_day)?,
            day: quota("SCREENSHARING_RELAY_GB_PER_DAY", default.day)?,
            month: quota("SCREENSHARING_RELAY_GB_PER_MONTH", default.month)?,
            room_connections: count(
                "SCREENSHARING_RELAY_CONNECTIONS_PER_ROOM",
                default.room_connections,
            )?,
            address_connections: count(
                "SCREENSHARING_RELAY_CONNECTIONS_PER_IP",
                default.address_connections,
            )?,
            viewer_connections: count(
                "SCREENSHARING_RELAY_CONNECTIONS_PER_VIEWER",
                default.viewer_connections,
            )?,
        };
        if quotas.viewer_connections > quotas.room_connections.min(quotas.address_connections) {
            return Err(
                "SCREENSHARING_RELAY_CONNECTIONS_PER_VIEWER is more than a room or an address may \
                 have: nobody would get a relay"
                    .to_owned(),
            );
        }
        let path = |name: &str| get(name).map(PathBuf::from);
        let relay_files = Files {
            usage: path(RELAY_USAGE_ENV),
            ledger: path("SCREENSHARING_RELAY_FILE"),
            stops: path("SCREENSHARING_RELAY_STOP_FILE"),
            traffic: path("SCREENSHARING_TRAFFIC_DIR"),
        };
        let default = Limits::default();
        let limits = Limits {
            rooms: count("SCREENSHARING_MAX_ROOMS", default.rooms)?,
            rooms_per_ip: count("SCREENSHARING_MAX_ROOMS_PER_IP", default.rooms_per_ip)?,
            viewers_per_room: count(
                "SCREENSHARING_MAX_VIEWERS_PER_ROOM",
                default.viewers_per_room,
            )?,
            viewers_per_ip: count("SCREENSHARING_MAX_VIEWERS_PER_IP", default.viewers_per_ip)?,
            room_rate: rate("SCREENSHARING_RATE_ROOMS", default.room_rate)?,
            join_rate: rate("SCREENSHARING_RATE_JOINS_PER_ROOM", default.join_rate)?,
            join_rate_per_ip: rate("SCREENSHARING_RATE_JOINS", default.join_rate_per_ip)?,
            return_rate: rate("SCREENSHARING_RATE_RETURNS", default.return_rate)?,
            connection_rate: rate("SCREENSHARING_RATE_CONNECTIONS", default.connection_rate)?,
            request_rate: rate("SCREENSHARING_RATE_REQUESTS", default.request_rate)?,
            page_rate: rate("SCREENSHARING_RATE_PAGES", default.page_rate)?,
            host_messages: rate("SCREENSHARING_RATE_HOST_MESSAGES", default.host_messages)?,
            viewer_messages: rate(
                "SCREENSHARING_RATE_VIEWER_MESSAGES",
                default.viewer_messages,
            )?,
        };
        Ok(Self {
            entry,
            turn,
            tls,
            acme_webroot,
            room_max_lifetime,
            http_addr,
            https_addr,
            acme_addr,
            max_connections_per_ip: count(
                MAX_CONNECTIONS_PER_IP_ENV,
                DEFAULT_MAX_CONNECTIONS_PER_IP,
            )?,
            max_connections: count(MAX_CONNECTIONS_ENV, DEFAULT_MAX_CONNECTIONS)?,
            limits,
            admin_socket: get(ADMIN_SOCKET_ENV).map(PathBuf::from),
            blocks_file: get(BLOCKS_FILE_ENV).map(PathBuf::from),
            quotas,
            relay_files,
            record_directory: path("SCREENSHARING_RECORD_DIR"),
            record_max_mb: count(
                "SCREENSHARING_RECORD_MAX_MB",
                record::DEFAULT_MAX_MB as usize,
            )? as u64,
        })
    }
}

/// A listen address like `0.0.0.0:443` or `[::]:443`, or `default` when unset.
fn addr(value: Option<&OsStr>, name: &str, default: &str) -> Result<SocketAddr, String> {
    let text = match value {
        Some(value) => value
            .to_str()
            .ok_or_else(|| format!("{name} is not valid UTF-8"))?,
        None => default,
    };
    text.parse()
        .map_err(|_| format!("{name}: {text:?} is not an address like 0.0.0.0:443"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const SECRET: &str = "test-room-secret-0123456789abcdefghij";

    fn load(vars: &[(&str, &str)]) -> Result<Config, String> {
        let map: HashMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        Config::load(|name| map.get(name).cloned())
    }

    #[test]
    fn test_defaults_need_only_the_room_secret() {
        let c = load(&[(ROOM_SECRET_ENV, SECRET)]).unwrap();
        assert_eq!(c.http_addr, "0.0.0.0:3000".parse().unwrap());
        assert_eq!(c.https_addr, "0.0.0.0:443".parse().unwrap());
        assert_eq!(c.acme_addr, "0.0.0.0:80".parse().unwrap());
        assert_eq!((c.max_connections_per_ip, c.max_connections), (30, 1000));
        assert_eq!(c.limits, Limits::default());
        assert!(!c.entry.open && c.entry.min_version.is_none());
        assert!(c.admin_socket.is_none() && c.blocks_file.is_none());
        assert_eq!(c.room_max_lifetime, Duration::from_secs(12 * 3600));
        assert!(c.tls.is_none() && c.acme_webroot.is_none() && c.turn.is_none());
        assert!(load(&[]).is_err(), "no room secret, no default");
    }

    #[test]
    fn test_local_tls_ports() {
        let c = load(&[
            (ROOM_SECRET_ENV, SECRET),
            (TLS_CERT_ENV, "/etc/x/fullchain.pem"),
            (TLS_KEY_ENV, "/etc/x/privkey.pem"),
            (ACME_WEBROOT_ENV, "/var/lib/acme"),
            (HTTPS_ADDR_ENV, "127.0.0.1:8443"),
            (ACME_ADDR_ENV, "127.0.0.1:8080"),
            (MAX_CONNECTIONS_PER_IP_ENV, "50"),
        ])
        .unwrap();
        assert_eq!(c.https_addr, "127.0.0.1:8443".parse().unwrap());
        assert_eq!(c.acme_addr, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(c.max_connections_per_ip, 50);
        assert_eq!(c.acme_webroot, Some(PathBuf::from("/var/lib/acme")));
        let v6 = load(&[(ROOM_SECRET_ENV, SECRET), (HTTP_ADDR_ENV, "[::]:3000")]).unwrap();
        assert_eq!(v6.http_addr, "[::]:3000".parse().unwrap());
    }

    /// Every variable of the table of limits changes what it says, and only that.
    #[test]
    fn test_every_limit_can_be_set() {
        let d = Limits::default();
        let seven = Rate::new(7, 8, 60);
        let expected = [
            (
                "MAX_ROOMS_PER_IP",
                Limits {
                    rooms_per_ip: 7,
                    ..d
                },
            ),
            ("MAX_ROOMS", Limits { rooms: 7, ..d }),
            (
                "MAX_VIEWERS_PER_ROOM",
                Limits {
                    viewers_per_room: 7,
                    ..d
                },
            ),
            (
                "MAX_VIEWERS_PER_IP",
                Limits {
                    viewers_per_ip: 7,
                    ..d
                },
            ),
            (
                "RATE_ROOMS",
                Limits {
                    room_rate: seven,
                    ..d
                },
            ),
            (
                "RATE_JOINS_PER_ROOM",
                Limits {
                    join_rate: seven,
                    ..d
                },
            ),
            (
                "RATE_JOINS",
                Limits {
                    join_rate_per_ip: seven,
                    ..d
                },
            ),
            (
                "RATE_RETURNS",
                Limits {
                    return_rate: seven,
                    ..d
                },
            ),
            (
                "RATE_CONNECTIONS",
                Limits {
                    connection_rate: seven,
                    ..d
                },
            ),
            (
                "RATE_REQUESTS",
                Limits {
                    request_rate: seven,
                    ..d
                },
            ),
            (
                "RATE_PAGES",
                Limits {
                    page_rate: seven,
                    ..d
                },
            ),
            (
                "RATE_HOST_MESSAGES",
                Limits {
                    host_messages: seven,
                    ..d
                },
            ),
            (
                "RATE_VIEWER_MESSAGES",
                Limits {
                    viewer_messages: seven,
                    ..d
                },
            ),
        ];
        for (name, limits) in expected {
            let value = if name.starts_with("MAX") {
                "7"
            } else {
                "7:8/m"
            };
            let name = format!("SCREENSHARING_{name}");
            assert!(
                include_str!("config.rs").contains(&format!("//! | `{name}` |")),
                "{name}"
            );
            assert_eq!(
                load(&[(ROOM_SECRET_ENV, SECRET), (&name, value)])
                    .unwrap()
                    .limits,
                limits
            );
        }
        let c = load(&[(ROOM_SECRET_ENV, SECRET), (MAX_CONNECTIONS_ENV, "7")]).unwrap();
        assert_eq!((c.max_connections_per_ip, c.max_connections), (30, 7));
    }

    #[test]
    fn test_bad_values_are_refused() {
        for (name, value) in [
            (HTTP_ADDR_ENV, "3000"),
            (HTTPS_ADDR_ENV, "localhost:443"),
            (ACME_ADDR_ENV, "0.0.0.0"),
            (MAX_CONNECTIONS_PER_IP_ENV, "0"),
            (MAX_CONNECTIONS_PER_IP_ENV, "1001"),
            (MAX_CONNECTIONS_PER_IP_ENV, "many"),
            (ROOM_MAX_LIFETIME_ENV, "5"),
            ("SCREENSHARING_MAX_ROOMS", "0"),
            ("SCREENSHARING_RATE_ROOMS", "20"),
            ("SCREENSHARING_RATE_PAGES", ""),
        ] {
            assert!(
                load(&[(ROOM_SECRET_ENV, SECRET), (name, value)]).is_err(),
                "{name}={value}"
            );
        }
        // The ACME webroot needs TLS, and its own address
        assert!(load(&[(ROOM_SECRET_ENV, SECRET), (ACME_WEBROOT_ENV, "/w")]).is_err());
        assert!(
            load(&[
                (ROOM_SECRET_ENV, SECRET),
                (TLS_CERT_ENV, "/c"),
                (TLS_KEY_ENV, "/k"),
                (ACME_WEBROOT_ENV, "/w"),
                (HTTPS_ADDR_ENV, "0.0.0.0:8443"),
                (ACME_ADDR_ENV, "0.0.0.0:8443"),
            ])
            .is_err()
        );
    }

    #[test]
    fn test_quotas_in_decimal_gigabytes() {
        let c = load(&[(ROOM_SECRET_ENV, SECRET)]).unwrap();
        assert_eq!(c.quotas, Quotas::default());
        assert_eq!(c.quotas.transmission, 4_000_000_000);
        assert_eq!(c.record_max_mb, 100);
        let c = load(&[
            (ROOM_SECRET_ENV, SECRET),
            ("SCREENSHARING_RELAY_GB_PER_ROOM", "0.5"),
            ("SCREENSHARING_RELAY_GB_PER_IP", "7"),
            ("SCREENSHARING_RELAY_GB_PER_DAY", "10"),
            ("SCREENSHARING_RELAY_GB_PER_MONTH", "80"),
        ])
        .unwrap();
        let expected = Quotas {
            transmission: 500_000_000,
            address_day: 7 * GB,
            day: 10 * GB,
            month: 80 * GB,
            ..Quotas::default()
        };
        assert_eq!(c.quotas, expected);
        for bad in ["", "0", "-1", "4GB", "nan", "inf", "1001"] {
            let var = "SCREENSHARING_RELAY_GB_PER_DAY";
            let e = load(&[(ROOM_SECRET_ENV, SECRET), (var, bad)]).unwrap_err();
            assert!(e.contains(var), "{bad}: {e}");
        }
    }

    #[test]
    fn test_connections_of_the_relay() {
        let load = |vars: [(&str, &str); 3]| {
            let vars: Vec<_> = vars
                .iter()
                .map(|(name, value)| (format!("SCREENSHARING_RELAY_CONNECTIONS_PER_{name}"), value))
                .collect();
            let mut all = vec![(ROOM_SECRET_ENV, SECRET)];
            all.extend(vars.iter().map(|(name, value)| (name.as_str(), **value)));
            load(&all).map(|c| c.quotas)
        };
        let expected = Quotas {
            room_connections: 20,
            address_connections: 25,
            viewer_connections: 4,
            ..Quotas::default()
        };
        let set = load([("ROOM", "20"), ("IP", "25"), ("VIEWER", "4")]);
        assert_eq!(set, Ok(expected));
        assert!(load([("ROOM", "2"), ("IP", "25"), ("VIEWER", "3")]).is_err());
        assert!(load([("ROOM", "9"), ("IP", "0"), ("VIEWER", "3")]).is_err());
    }

    #[test]
    fn test_it_is_open_only_if_told_so() {
        let load = |name, value| load(&[(ROOM_SECRET_ENV, SECRET), (name, value)]);
        let open = |value| load(OPEN_ENV, value).map(|c| c.entry.open);
        assert_eq!((open("yes"), open("no")), (Ok(true), Ok(false)));
        for bad in ["", "1", "true", "YES", "yes "] {
            assert!(open(bad).is_err(), "{bad:?}");
        }
        let least = |value| load(MIN_VERSION_ENV, value).map(|c| c.entry.min_version);
        assert_eq!(least("0.2.0"), Ok(Some(Version(0, 2, 0))));
        assert!(least("").is_err() && least("0.2").is_err() && least("v0.2.0").is_err());
    }

    #[test]
    fn test_turn_and_its_errors_never_show_secrets() {
        let turn_secret = "turn-shared-secret-for-tests-0123456789";
        let c = load(&[
            (ROOM_SECRET_ENV, SECRET),
            (TURN_SECRET_ENV, turn_secret),
            (TURN_URLS_ENV, "turn:203.0.113.7:3478"),
        ])
        .unwrap();
        assert!(c.turn.is_some());
        let debug = format!("{c:?}");
        assert!(
            !debug.contains(SECRET) && !debug.contains(turn_secret),
            "{debug}"
        );
        let e = load(&[(ROOM_SECRET_ENV, SECRET), (TURN_SECRET_ENV, turn_secret)]).unwrap_err();
        assert!(!e.contains(turn_secret), "{e}");
    }
}
