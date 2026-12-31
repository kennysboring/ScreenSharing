//! What is not shown on the panel's errors nor written to the log: addresses, links, and anything
//! that looks like a key, a token or a room's id. Nothing that is known of prints them; this is for
//! what a library may say, and for what is added later.

use std::net::{IpAddr, SocketAddr};

const HIDDEN: &str = "(...)";
/// The shortest token or id in use is longer.
const KEY_LEN: usize = 24;

/// `text` without them, nor what is in `known`.
pub fn hide(text: &str, known: &[&str]) -> String {
    // An SDP or a candidate is all addresses and keys
    if ["candidate:", "a=ice-", "a=fingerprint", "c=IN "]
        .iter()
        .any(|part| text.contains(part))
    {
        return HIDDEN.to_owned();
    }
    let mut text = text.to_owned();
    for known in known.iter().filter(|known| !known.is_empty()) {
        text = text.replace(known, HIDDEN);
    }
    let words: Vec<&str> = text
        .split(' ')
        .map(|word| if tells(word) { HIDDEN } else { word })
        .collect();
    words.join(" ")
}

fn tells(word: &str) -> bool {
    word.contains("://")
        || word
            .split(|c: char| !(c.is_ascii_alphanumeric() || "._:+-[]%".contains(c)))
            .any(|part| is_address(part) || is_key(part))
}

fn is_address(part: &str) -> bool {
    let part = part.trim_matches(['.', '-', '+', '_']);
    // `::1` begins with one, and `address:` ends with one
    [part, part.trim_end_matches(':'), part.trim_matches(':')]
        .iter()
        .any(|part| {
            let bare = part.trim_start_matches('[').trim_end_matches(']');
            let bare = bare.split('%').next().unwrap_or(bare);
            part.parse::<SocketAddr>().is_ok() || bare.parse::<IpAddr>().is_ok()
        })
}

fn is_key(part: &str) -> bool {
    part.split([':', '.'])
        .any(|part| part.len() >= KEY_LEN && part.bytes().any(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_what_tells_something_is_hidden() {
        for (text, shown) in [
            ("connect 203.0.113.7:443: refused", "connect (...) refused"),
            ("from=203.0.113.7,", "(...)"),
            ("(203.0.113.7)", "(...)"),
            ("[2001:db8::1]:443 is gone", "(...) is gone"),
            ("at ::1, fe80::1%eth0", "at (...) (...)"),
            ("open https://stream.example/room/x now", "open (...) now"),
            (
                "DELETE /rooms/0b8f7a52-9d1c-4c55-8a5e-1f0e2d3c4b5a, over",
                "DELETE (...) over",
            ),
            ("token:0123456789abcdef0123456789abcdef", "(...)"),
            ("to stream.example, again", "to (...), again"),
            ("x candidate:1 1 udp 1 203.0.113.7 5000 typ host", "(...)"),
        ] {
            assert_eq!(hide(text, &["stream.example"]), shown);
        }
    }

    #[test]
    fn test_the_rest_stays() {
        for text in [
            "rate: 6000 → 1500 kbit/s (start)",
            "screen: captured 1920x1080, sending 1280x720, level 4.0",
            "kernel 7.3.7-arch1-1: ok at 12:34:56",
            "/home/ana/.config/screensharing/server.conf: line 3",
            "crate::module::function took 3.25 ms",
        ] {
            assert_eq!(hide(text, &[""]), text);
        }
    }
}
