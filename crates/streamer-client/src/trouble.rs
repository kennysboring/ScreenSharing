//! What ends a transmission, or keeps one from starting: its kind, for the panel to explain in
//! plain words, and its detail, which is what the terminal has always shown.

use crate::hidden::hide;
use common::secret::Secret;
use serde::Serialize;
use std::fmt;

#[cfg_attr(not(feature = "screen"), allow(dead_code))] // most are about the screen
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    /// The server does not answer, or not as it should
    ServerSilent,
    /// The server does not take our secret
    ServerRefused,
    /// It wants one, and we have none
    PasswordNeeded,
    /// Every room is taken
    ServerFull,
    /// This address made too many rooms, or has too many open
    TooManyRooms,
    /// This address is blocked
    Blocked,
    /// The server takes only newer programs
    OldVersion,
    /// The server's administrator ended the transmission
    RoomEnded,
    /// No server for long, and nobody watching
    ServerGone,
    /// The person closed the dialog that asks for the screen: nothing is wrong
    Cancelled,
    /// The system's dialog could not be shown, or did not work
    Portal,
    /// Nobody tried to encode on this kernel, where it may hang the GPU
    Kernel,
    /// No graphics card that can be used
    NoEncoder,
    /// Which card would encode cannot be told
    CardUnclear,
    /// The last encoder still runs, and no other starts beside it
    EncoderStuck,
    /// Sharing was ended outside the program (KDE's indicator)
    SharingEnded,
    /// The other screen could not be captured, and the one of before was gone by then
    NewScreen,
    /// Opened by its icon: there is no file that says which server, or it is not right
    SettingsMissing,
    SettingsWrong,
    /// Nor is the one with the room secret
    SecretWrong,
    /// The capture did not start, or ended on its own
    Capture,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trouble {
    pub kind: Kind,
    pub detail: String,
}

impl Kind {
    /// The server will say the same until something changes, there or here: nothing to insist on.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::ServerRefused | Self::PasswordNeeded | Self::Blocked | Self::OldVersion
        )
    }

    /// Of what the person has to write, and can be looked at again.
    pub fn is_of_settings(self) -> bool {
        matches!(
            self,
            Self::SettingsMissing | Self::SettingsWrong | Self::SecretWrong
        )
    }
}

impl Trouble {
    pub fn new(kind: Kind, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self { kind, detail }
    }

    /// The detail for the panel's page, which may end up in a picture sent to someone: without
    /// addresses, nor anything that looks like a key. The errors carry none that is known of.
    pub fn for_panel(&self, secret: Option<&Secret>) -> String {
        // The kernel's says how to go ahead all the same, on the command line: not from here
        let detail = match self.detail.split_once(" --allow-unsafe-kernel") {
            Some((detail, _)) => detail,
            None => &self.detail,
        };
        hide(detail, &[secret.map_or("", Secret::expose)])
    }
}

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

#[cfg(feature = "vaapi")]
impl From<vaapi_encoder::gpu::Refusal> for Trouble {
    fn from(why: vaapi_encoder::gpu::Refusal) -> Self {
        use vaapi_encoder::gpu::Refusal;
        let kind = match &why {
            Refusal::Kernel(_) => Kind::Kernel,
            Refusal::Unsupported(_) => Kind::NoEncoder,
            Refusal::Unclear(_) => Kind::CardUnclear,
        };
        Self::new(kind, why.to_string())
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

    #[cfg(feature = "vaapi")]
    #[test]
    fn test_the_kernels_refusal_does_not_say_how_to_ignore_it() {
        let secret = Secret::new("a-secret-of-this-test-and-nothing-else".to_owned()).unwrap();
        let refusal = vaapi_encoder::kernel::check_encode_kernel("7.2.11-arch1-1", false);
        let shown = Trouble::new(Kind::Kernel, refusal.unwrap_err()).for_panel(Some(&secret));
        assert!(shown.starts_with("kernel 7.2.11-arch1-1: "), "{shown}");
        assert!(shown.ends_with("Nothing was opened."), "{shown}");
        assert!(!shown.contains("unsafe") && !shown.contains("override"));
    }

    #[cfg(feature = "vaapi")]
    #[test]
    fn test_each_refusal_of_the_card_is_told_apart() {
        use vaapi_encoder::gpu::{NO_DISPLAY, NO_ENCODER, Refusal, is_of_the_card};
        for (why, kind) in [
            (Refusal::Kernel("x".to_owned()), Kind::Kernel),
            (Refusal::Unsupported("x".to_owned()), Kind::NoEncoder),
            (Refusal::Unclear("x".to_owned()), Kind::CardUnclear),
        ] {
            assert_eq!(Trouble::from(why), Trouble::new(kind, "x"));
        }
        // As they come from the capture, which puts more around
        assert!(is_of_the_card(&format!(
            "opening the encoder: {NO_ENCODER} for"
        )));
        assert!(is_of_the_card(&format!(
            "{NO_DISPLAY} on the graphics card"
        )));
        assert!(!is_of_the_card("vaCreateSurfaces: 0x12"));
    }

    #[test]
    fn test_the_panel_gets_no_address_and_no_key() {
        let key = "a-secret-of-this-test-and-nothing-else";
        let secret = Secret::new(key.to_owned()).unwrap();
        let shown = |detail: &str| Trouble::from(detail).for_panel(Some(&secret));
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
