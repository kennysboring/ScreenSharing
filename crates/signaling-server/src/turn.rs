//! Temporary TURN credentials, as coturn checks them with `use-auth-secret` (the "TURN REST
//! API" draft): username `<expiry unix time>:<id>`, password base64(HMAC-SHA1(secret,
//! username)). coturn knows the secret too; neither side ever sees a stored user.
//!
//! Configured with the TURN secret (SCREENSHARING_TURN_SECRET, or a 0600 file in
//! SCREENSHARING_TURN_SECRET_FILE) and the server URLs (SCREENSHARING_TURN_URLS, comma
//! separated `turn:` / `turns:` URLs), both or neither: without them the clients use STUN only.

use base64::{Engine, engine::general_purpose::STANDARD};
use common::{
    IceServer,
    secret::{Secret, load_named},
};
use ring::hmac;
use std::{
    ffi::OsStr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const TURN_SECRET_ENV: &str = "SCREENSHARING_TURN_SECRET";
pub const TURN_SECRET_FILE_ENV: &str = "SCREENSHARING_TURN_SECRET_FILE";
pub const TURN_URLS_ENV: &str = "SCREENSHARING_TURN_URLS";
/// How long a credential works for a new allocation. Long enough for a session's allocation
/// refreshes in practice; a new set goes out with every viewer.
pub const CREDENTIAL_TTL: Duration = Duration::from_secs(6 * 3600);

/// The TURN configuration as the handlers get it: `None` without TURN.
pub type SharedTurn = std::sync::Arc<Option<TurnConfig>>;

/// Fresh TURN servers for one peer connection, or `None` without TURN.
pub fn fresh(turn: &SharedTurn) -> Option<Vec<IceServer>> {
    turn.as_ref()
        .as_ref()
        .map(|t| t.ice_servers(SystemTime::now()))
}

#[derive(Debug)]
pub struct TurnConfig {
    secret: Secret,
    urls: Vec<String>,
}

impl TurnConfig {
    /// From the variables' values: secret and URLs together, or nothing (`None`).
    /// `credentials`: the systemd credentials directory, if any (see common::secret).
    pub fn load(
        secret: Option<&OsStr>,
        secret_file: Option<&OsStr>,
        urls: Option<&OsStr>,
        credentials: Option<&OsStr>,
    ) -> Result<Option<Self>, String> {
        let secret_set = secret.is_some() || secret_file.is_some();
        match (secret_set, urls) {
            (false, None) => Ok(None),
            (true, Some(urls)) => Ok(Some(Self {
                secret: load_named(
                    secret,
                    secret_file,
                    TURN_SECRET_ENV,
                    TURN_SECRET_FILE_ENV,
                    credentials,
                )?,
                urls: parse_urls(urls)?,
            })),
            _ => Err(format!(
                "set both the TURN secret ({TURN_SECRET_ENV} or {TURN_SECRET_FILE_ENV}) and \
                 {TURN_URLS_ENV}, or neither"
            )),
        }
    }

    /// The TURN servers with a new credential valid for [`CREDENTIAL_TTL`] from `now`. The id
    /// is random, never the room's.
    pub fn ice_servers(&self, now: SystemTime) -> Vec<IceServer> {
        let expiry = now
            .checked_add(CREDENTIAL_TTL)
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let id = Uuid::new_v4().simple().to_string();
        let (username, password) = credential(self.secret.expose().as_bytes(), expiry, &id);
        vec![IceServer {
            urls: self.urls.clone(),
            username: Some(username),
            credential: Some(password),
        }]
    }
}

/// `turn:` or `turns:` URLs separated by commas.
fn parse_urls(value: &OsStr) -> Result<Vec<String>, String> {
    let text = value
        .to_str()
        .ok_or_else(|| format!("{TURN_URLS_ENV} is not valid UTF-8"))?;
    let urls: Vec<String> = text.split(',').map(|u| u.trim().to_owned()).collect();
    for url in &urls {
        let valid = (url.starts_with("turn:") || url.starts_with("turns:"))
            && url.len() > "turns:".len()
            && !url.contains(char::is_whitespace);
        if !valid {
            return Err(format!(
                "{TURN_URLS_ENV}: {url:?} is not a turn: or turns: URL"
            ));
        }
    }
    Ok(urls)
}

/// The username and password for `id` until `expiry` (unix seconds).
pub fn credential(secret: &[u8], expiry: u64, id: &str) -> (String, String) {
    let username = format!("{expiry}:{id}");
    let password = hmac_sha1_base64(secret, username.as_bytes());
    (username, password)
}

/// base64(HMAC-SHA1(key, message)). SHA-1 is what the TURN REST scheme and coturn use.
fn hmac_sha1_base64(key: &[u8], message: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    STANDARD.encode(hmac::sign(&key, message).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "turn-shared-secret-for-tests-0123456789";

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn hmac_sha1_hex(key: &[u8], message: &[u8]) -> String {
        let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
        hex(hmac::sign(&key, message).as_ref())
    }

    #[test]
    fn test_hmac_sha1_rfc_2202_vectors() {
        assert_eq!(
            hmac_sha1_hex(&[0x0b; 20], b"Hi There"),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
        assert_eq!(
            hmac_sha1_hex(b"Jefe", b"what do ya want for nothing?"),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
    }

    #[test]
    fn test_credential_matches_an_independent_computation() {
        // printf '%s' "1700000000:viewer-7f3a" \
        //   | openssl dgst -sha1 -hmac "turn-shared-secret-for-tests-0123456789" -binary | base64
        assert_eq!(
            credential(SECRET.as_bytes(), 1_700_000_000, "viewer-7f3a"),
            (
                "1700000000:viewer-7f3a".to_owned(),
                "v1q9cGzqvgZ1OC0a7u5zY1XSDFE=".to_owned()
            )
        );
    }

    /// `TurnConfig::load` outside systemd.
    fn load(
        secret: Option<&OsStr>,
        file: Option<&OsStr>,
        urls: Option<&OsStr>,
    ) -> Result<Option<TurnConfig>, String> {
        TurnConfig::load(secret, file, urls, None)
    }

    fn config() -> TurnConfig {
        load(
            Some(OsStr::new(SECRET)),
            None,
            Some(OsStr::new(
                "turn:203.0.113.7:3478?transport=udp, turns:203.0.113.7:5349?transport=tcp",
            )),
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn test_ice_servers_expire_after_the_ttl_with_a_random_id() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let servers = config().ice_servers(now);
        assert_eq!(servers.len(), 1);
        let s = &servers[0];
        assert_eq!(
            s.urls,
            [
                "turn:203.0.113.7:3478?transport=udp",
                "turns:203.0.113.7:5349?transport=tcp"
            ]
        );
        let username = s.username.as_deref().unwrap();
        let (expiry, id) = username.split_once(':').unwrap();
        assert_eq!(expiry, (1_700_000_000 + 6 * 3600).to_string());
        assert_eq!(id.len(), 32);
        assert_eq!(
            s.credential.as_deref(),
            Some(hmac_sha1_base64(SECRET.as_bytes(), username.as_bytes()).as_str())
        );
        // Every call gets its own id
        let again = config().ice_servers(now);
        assert_ne!(again[0].username, s.username);
    }

    #[test]
    fn test_load_needs_both_or_neither_and_valid_urls() {
        assert!(load(None, None, None).unwrap().is_none());
        let urls = Some(OsStr::new("turn:203.0.113.7:3478"));
        assert!(load(Some(OsStr::new(SECRET)), None, None).is_err());
        assert!(load(None, None, urls).is_err());
        assert!(load(Some(OsStr::new("short")), None, urls).is_err());
        for bad in [
            "",
            "stun:203.0.113.7",
            "http://x",
            "turn:",
            "turn:a b",
            "turn:a,,turn:b",
        ] {
            assert!(
                load(Some(OsStr::new(SECRET)), None, Some(OsStr::new(bad))).is_err(),
                "{bad}"
            );
        }
        let e = load(Some(OsStr::new(SECRET)), None, None).unwrap_err();
        assert!(!e.contains(SECRET));
    }

    #[test]
    fn test_debug_hides_the_secret() {
        let text = format!("{:?}", config());
        assert!(!text.contains(SECRET), "{text}");
    }
}
