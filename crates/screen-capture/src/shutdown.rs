//! Why and when the capture stops.
//!
//! Every trigger ends the same way: the capture thread quits its PipeWire main loop, its
//! objects drop (stream, surfaces, VPP, encoder) and the portal session is closed from tokio.
//! The triggers:
//! - the app asks (it is quitting, or Ctrl+C): [`StopReason::Requested`];
//! - the user stops sharing (compositor indicator, portal), seen as the stream going
//!   Unconnected after it had connected or as the portal session closing:
//!   [`StopReason::SharingEnded`];
//! - a PipeWire or VA-API error: [`StopReason::Failed`].
//!
//! Several can fire for one event (closing the session also disconnects the stream); the
//! first one is the reason. Only `Requested` is a normal end: in the others the capture ended
//! on its own and the streamer-client exits with an error.

use std::fmt;

/// The PipeWire stream states (`pw_stream_state`), mirrored to test without PipeWire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamState {
    Unconnected,
    Connecting,
    Paused,
    Streaming,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Requested,
    SharingEnded,
    Failed(String),
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Requested => f.write_str("capture stopped"),
            Self::SharingEnded => f.write_str("screen sharing was stopped outside the app"),
            Self::Failed(e) => write!(f, "capture failed: {e}"),
        }
    }
}

#[derive(Debug, Default)]
pub struct Shutdown {
    reason: Option<StopReason>,
    /// The stream reached Paused or Streaming at least once
    connected: bool,
}

impl Shutdown {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a reason to stop. `true` only for the first one: that is when the caller quits
    /// the main loop; later reasons are ignored.
    pub fn stop(&mut self, reason: StopReason) -> bool {
        if self.reason.is_some() {
            return false;
        }
        self.reason = Some(reason);
        true
    }

    /// The stream's new state. Pausing is not an end (the compositor may pause its side);
    /// Unconnected is the user stopping the share once connected, or a failure before that.
    pub fn on_stream_state(&mut self, state: &StreamState) -> bool {
        match state {
            StreamState::Paused | StreamState::Streaming => {
                self.connected = true;
                false
            }
            StreamState::Connecting => false,
            StreamState::Unconnected if self.connected => self.stop(StopReason::SharingEnded),
            StreamState::Unconnected => self.stop(StopReason::Failed(
                "the PipeWire stream disconnected before it started".to_owned(),
            )),
            StreamState::Error(e) => self.stop(StopReason::Failed(format!("PipeWire stream: {e}"))),
        }
    }

    /// The portal closed the session (`Session::receive_closed`).
    pub fn on_portal_closed(&mut self) -> bool {
        self.stop(StopReason::SharingEnded)
    }

    pub fn reason(&self) -> Option<&StopReason> {
        self.reason.as_ref()
    }

    /// How the capture ended, once its loop has returned: `Ok` only if the app asked.
    pub fn into_outcome(self) -> Result<(), StopReason> {
        match self.reason {
            Some(StopReason::Requested) => Ok(()),
            Some(reason) => Err(reason),
            None => Err(StopReason::Failed(
                "the capture loop ended without a reason".to_owned(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streaming() -> Shutdown {
        let mut s = Shutdown::new();
        for state in [
            StreamState::Connecting,
            StreamState::Paused,
            StreamState::Streaming,
        ] {
            assert!(!s.on_stream_state(&state));
        }
        s
    }

    #[test]
    fn test_requested_stop_is_a_normal_end() {
        let mut s = streaming();
        assert!(s.stop(StopReason::Requested));
        // Quitting disconnects the stream too; that must not turn into an error
        assert!(!s.on_stream_state(&StreamState::Unconnected));
        assert_eq!(s.into_outcome(), Ok(()));
    }

    #[test]
    fn test_user_ending_the_share_is_an_error_exit() {
        let mut s = streaming();
        assert!(
            s.on_stream_state(&StreamState::Unconnected),
            "quit the loop"
        );
        assert_eq!(s.reason(), Some(&StopReason::SharingEnded));
        // The portal reports the same event a moment later; Ctrl+C after it changes nothing
        assert!(!s.on_portal_closed());
        assert!(!s.stop(StopReason::Requested));
        assert_eq!(s.into_outcome(), Err(StopReason::SharingEnded));
    }

    #[test]
    fn test_portal_closing_first() {
        let mut s = streaming();
        assert!(s.on_portal_closed());
        assert!(!s.on_stream_state(&StreamState::Unconnected));
        assert_eq!(s.into_outcome(), Err(StopReason::SharingEnded));
    }

    #[test]
    fn test_pausing_is_not_an_end() {
        let mut s = streaming();
        assert!(!s.on_stream_state(&StreamState::Paused));
        assert!(!s.on_stream_state(&StreamState::Streaming));
        assert_eq!(s.reason(), None);
    }

    #[test]
    fn test_stream_error_and_early_disconnect_are_failures() {
        let mut s = streaming();
        assert!(s.on_stream_state(&StreamState::Error("no memory".to_owned())));
        assert_eq!(
            s.reason(),
            Some(&StopReason::Failed("PipeWire stream: no memory".to_owned()))
        );

        let mut early = Shutdown::new();
        assert!(!early.on_stream_state(&StreamState::Connecting));
        assert!(early.on_stream_state(&StreamState::Unconnected));
        assert!(matches!(early.reason(), Some(StopReason::Failed(_))));
    }

    #[test]
    fn test_va_error_wins_over_the_disconnect_it_causes() {
        let mut s = streaming();
        assert!(s.stop(StopReason::Failed("vaCreateSurfaces: 1".to_owned())));
        assert!(!s.on_stream_state(&StreamState::Unconnected));
        assert_eq!(
            s.into_outcome(),
            Err(StopReason::Failed("vaCreateSurfaces: 1".to_owned()))
        );
    }

    #[test]
    fn test_loop_ending_without_a_reason_is_a_failure() {
        assert!(matches!(
            Shutdown::new().into_outcome(),
            Err(StopReason::Failed(_))
        ));
    }
}
