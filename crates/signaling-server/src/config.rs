//! The server's configuration, all from environment variables. Secrets have no default: the
//! room secret is required, TURN is optional. Defaults exist only for addresses and limits.
//!
//! | Variable | Meaning | Default |
//! |---|---|---|
//! | `SCREENSHARING_ROOM_SECRET` / `_FILE` | secret for POST /rooms (value, or a 0600 file) | required |
//! | `SCREENSHARING_TURN_SECRET` / `_FILE` | TURN REST secret, shared with coturn | none (STUN only) |
//! | `SCREENSHARING_TURN_URLS` | comma-separated `turn:` / `turns:` URLs | none |
//! | `SCREENSHARING_TLS_CERT`, `SCREENSHARING_TLS_KEY` | PEM certificate chain and key | none (plain HTTP) |
//! | `SCREENSHARING_ACME_WEBROOT` | certbot --webroot directory, served on the ACME address | none (closed) |
//! | `SCREENSHARING_HTTP_ADDR` | listen address without TLS | `0.0.0.0:3000` |
//! | `SCREENSHARING_HTTPS_ADDR` | listen address with TLS | `0.0.0.0:443` |
//! | `SCREENSHARING_ACME_ADDR` | listen address of the ACME challenge | `0.0.0.0:80` |
//! | `SCREENSHARING_MAX_CONNECTIONS_PER_IP` | open connections per client IP, 1..=1000 | 30 |
//! | `SCREENSHARING_ROOM_MAX_LIFETIME_SECS` | longest life of a room, 60..=604800 | 43200 |

use crate::{
    limits::DEFAULT_MAX_CONNECTIONS_PER_IP,
    rooms::{ROOM_MAX_LIFETIME_ENV, room_max_lifetime},
    tls::{ACME_WEBROOT_ENV, TLS_CERT_ENV, TLS_KEY_ENV, TlsPaths, tls_paths},
    turn::{TURN_SECRET_ENV, TURN_SECRET_FILE_ENV, TURN_URLS_ENV, TurnConfig},
};
use common::secret::{
    self, CREDENTIALS_DIRECTORY_ENV, ROOM_SECRET_ENV, ROOM_SECRET_FILE_ENV, Secret,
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
const DEFAULT_HTTP_ADDR: &str = "0.0.0.0:3000";
const DEFAULT_HTTPS_ADDR: &str = "0.0.0.0:443";
const DEFAULT_ACME_ADDR: &str = "0.0.0.0:80";
const MAX_CONNECTIONS_RANGE: std::ops::RangeInclusive<usize> = 1..=1000;

#[derive(Debug)]
pub struct Config {
    pub room_secret: Secret,
    pub turn: Option<TurnConfig>,
    pub tls: Option<TlsPaths>,
    pub acme_webroot: Option<PathBuf>,
    pub room_max_lifetime: Duration,
    pub http_addr: SocketAddr,
    pub https_addr: SocketAddr,
    pub acme_addr: SocketAddr,
    pub max_connections_per_ip: usize,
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
        let room_secret = secret::load(
            get(ROOM_SECRET_ENV).as_deref(),
            get(ROOM_SECRET_FILE_ENV).as_deref(),
            credentials.as_deref(),
        )?;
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
        let max_connections_per_ip = match get(MAX_CONNECTIONS_PER_IP_ENV) {
            None => DEFAULT_MAX_CONNECTIONS_PER_IP,
            Some(value) => value
                .to_str()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|n| MAX_CONNECTIONS_RANGE.contains(n))
                .ok_or_else(|| {
                    format!(
                        "{MAX_CONNECTIONS_PER_IP_ENV} must be a whole number in {}..={}",
                        MAX_CONNECTIONS_RANGE.start(),
                        MAX_CONNECTIONS_RANGE.end()
                    )
                })?,
        };
        Ok(Self {
            room_secret,
            turn,
            tls,
            acme_webroot,
            room_max_lifetime,
            http_addr,
            https_addr,
            acme_addr,
            max_connections_per_ip,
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
        assert_eq!(c.max_connections_per_ip, 30);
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
