//! What ends a transmission, or keeps one from starting: its kind, for the panel to explain in
//! plain words, and its detail, which is what the terminal has always shown.

use common::secret::Secret;
use serde::Serialize;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    /// The server does not answer, or not as it should
    ServerSilent,
    /// The server does not take our secret
    ServerRefused,
    /// Every room is taken
    ServerFull,
    /// No server for long, and nobody watching
    ServerGone,
    /// The capture ended on its own
    Capture,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trouble {
    pub kind: Kind,
    pub detail: String,
}

impl Trouble {
    pub fn new(kind: Kind, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self { kind, detail }
    }

    /// The detail for the panel's page, which may end up in a picture sent to someone: without
    /// addresses, nor anything that looks like a key. The errors carry none that is known of.
    pub fn for_panel(&self, secret: &Secret) -> String {
        let text = self.detail.replace(secret.expose(), HIDDEN);
        let words: Vec<&str> = text.split(' ').map(without_secrets).collect();
        words.join(" ")
    }
}

const HIDDEN: &str = "(...)";

fn without_secrets(word: &str) -> &str {
    let bare = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let place = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '[' && c != ']');
    let ip = place.trim_start_matches('[').trim_end_matches(']');
    let is_address = word.contains("://")
        || place.parse::<std::net::SocketAddr>().is_ok()
        || ip.parse::<std::net::IpAddr>().is_ok();
    let is_key = bare.len() >= 24
        && bare.bytes().any(|b| b.is_ascii_digit())
        && !bare.contains('.')
        && !word.starts_with('/');
    if is_address || is_key { HIDDEN } else { word }
}

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl From<String> for Trouble {
    fn from(detail: String) -> Self {
        Self::new(Kind::Other, detail)
    }
}

impl From<&str> for Trouble {
    fn from(detail: &str) -> Self {
        Self::new(Kind::Other, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_panel_gets_no_address_and_no_key() {
        let key = "a-secret-of-this-test-and-nothing-else";
        let secret = Secret::new(key.to_owned()).unwrap();
        let shown = |detail: &str| Trouble::from(detail).for_panel(&secret);
        for (detail, expected) in [
            (
                "Error: error sending request for url (https://stream.example/rooms)",
                "Error: error sending request for url (...)",
            ),
            ("connect 203.0.113.7:443: refused", "connect (...) refused"),
            ("[2001:db8::1]:443 is gone", "(...) is gone"),
            (
                "room 0b8f7a52-9d1c-4c55-8a5e-1f0e2d3c4b5a, over",
                "room (...) over",
            ),
            (
                &format!("bad header Bearer={key}"),
                "bad header Bearer=(...)",
            ),
            // What helps stays
            (
                "vaCreateSurfaces: 0x12, kernel 7.3.7-arch1-1 at 12:30",
                "vaCreateSurfaces: 0x12, kernel 7.3.7-arch1-1 at 12:30",
            ),
        ] {
            assert_eq!(shown(detail), expected);
        }
    }
}
