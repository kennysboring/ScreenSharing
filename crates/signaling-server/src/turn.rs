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
use std::ffi::OsStr;

pub const TURN_SECRET_ENV: &str = "SCREENSHARING_TURN_SECRET";
pub const TURN_SECRET_FILE_ENV: &str = "SCREENSHARING_TURN_SECRET_FILE";
pub const TURN_URLS_ENV: &str = "SCREENSHARING_TURN_URLS";
/// How long a credential works for a new allocation: it goes to the viewer with the offer, which it
/// answers at once. What was allocated goes on after it (coturn lets it be refreshed).
pub const CREDENTIAL_TTL_SECS: u64 = 120;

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

    /// The TURN servers with a new credential for `id`, valid for [`CREDENTIAL_TTL_SECS`] from `now`
    /// (unix seconds). The id is never the room's.
    pub fn ice_servers(&self, now: u64, id: &str) -> Vec<IceServer> {
        let expiry = now + CREDENTIAL_TTL_SECS;
        let (username, password) = credential(self.secret.expose().as_bytes(), expiry, id);
        vec![IceServer {
            urls: self.urls.clone(),
            username: Some(username),
            credential: Some(password),
        }]
    }

    /// What is left without a relay: the same servers also say to a page its public address (STUN),
    /// which costs no relay and takes no credential. Some networks reach no other that does.
    pub fn stun_only(&self) -> Vec<IceServer> {
        let udp = |url: &String| {
            let (host, options) = url.strip_prefix("turn:")?.split_once('?').unzip();
            let host = host.or(url.strip_prefix("turn:"))?;
            (options != Some("transport=tcp")).then(|| format!("stun:{host}"))
        };
        let urls: Vec<String> = self.urls.iter().filter_map(udp).collect();
        if urls.is_empty() {
            return Vec::new();
        }
        vec![IceServer {
            urls,
            username: None,
            credential: None,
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
    fn test_without_a_relay_the_public_address_is_still_told() {
        let of = |urls: &str| {
            let secret = "turn-shared-secret-for-tests-0123456789";
            let turn =
                TurnConfig::load(Some(OsStr::new(secret)), None, Some(OsStr::new(urls)), None);
            turn.unwrap().unwrap().stun_only()
        };
        let servers = of("turn:t.example:3478?transport=udp,turns:t.example:5349?transport=tcp");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].urls, ["stun:t.example:3478"]);
        assert!(servers[0].username.is_none() && servers[0].credential.is_none());
        assert_eq!(of("turn:t.example:3478")[0].urls, ["stun:t.example:3478"]);
        assert!(of("turn:t.example:3478?transport=tcp").is_empty());
        assert!(of("turns:t.example:5349").is_empty());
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
    fn test_ice_servers_expire_after_the_ttl() {
        let servers = config().ice_servers(1_700_000_000, "key.random");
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
        assert_eq!(expiry, "1700000120");
        assert_eq!(id, "key.random");
        assert_eq!(
            s.credential.as_deref(),
            Some(hmac_sha1_base64(SECRET.as_bytes(), username.as_bytes()).as_str())
        );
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
