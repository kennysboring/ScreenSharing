//! When each phase of a viewer's handshake happened, counted from ViewerJoined, printed as one
//! line when the session subscribes to the frames. The encoder warm-up at join only helps if
//! the session subscribes within ~1 s, so this shows where the time goes.
//!
//! Only times: no token, SDP or ICE candidate.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

/// A phase of the handshake, in the order they normally happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The offer went out to the signaling server
    OfferSent,
    /// The viewer's answer was applied
    AnswerApplied,
    /// ICE found a working candidate pair
    IceConnected,
    /// DTLS done: the peer connection is connected
    Connected,
}

/// The handshake times of one viewer.
#[derive(Debug)]
pub struct Handshake {
    joined: Instant,
    /// Time since `joined` of each phase, in [`Phase`] order
    phases: [Option<Duration>; 4],
}

/// Shared by the session, its event handler and its video task. Locked only to record one
/// phase or print the line, never across an await.
pub type SharedHandshake = Arc<Mutex<Handshake>>;

impl Handshake {
    /// The viewer joined at `joined`.
    pub fn new(joined: Instant) -> Self {
        Self {
            joined,
            phases: [None; 4],
        }
    }

    pub fn shared(joined: Instant) -> SharedHandshake {
        Arc::new(Mutex::new(Self::new(joined)))
    }

    /// `phase` happened at `now`; only its first time counts (ICE can reconnect later).
    pub fn mark(&mut self, phase: Phase, now: Instant) {
        self.phases[phase as usize].get_or_insert(now.saturating_duration_since(self.joined));
    }

    /// The log line once the session subscribed at `now`. A phase not seen shows as `-`.
    pub fn line(&self, now: Instant) -> String {
        let at = |d: Option<Duration>| d.map_or("-".to_owned(), |d| d.as_millis().to_string());
        let [offer, answer, ice, connected] = self.phases;
        format!(
            "video: subscribed {} ms after the viewer joined (ms since join: offer sent {}, \
             answer applied {}, ICE connected {}, connected {})",
            now.saturating_duration_since(self.joined).as_millis(),
            at(offer),
            at(answer),
            at(ice),
            at(connected)
        )
    }
}

/// Whether `phase` happened.
pub fn reached(handshake: &SharedHandshake, phase: Phase) -> bool {
    handshake
        .lock()
        .is_ok_and(|h| h.phases[phase as usize].is_some())
}

/// Records `phase` now in `handshake`. A poisoned lock only loses a log value.
pub fn mark(handshake: &SharedHandshake, phase: Phase) {
    if let Ok(mut h) = handshake.lock() {
        h.mark(phase, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn test_line_with_every_phase() {
        let t0 = Instant::now();
        let mut h = Handshake::new(t0);
        h.mark(Phase::OfferSent, t0 + 12 * MS);
        h.mark(Phase::AnswerApplied, t0 + 340 * MS);
        h.mark(Phase::IceConnected, t0 + 910 * MS);
        h.mark(Phase::Connected, t0 + 1080 * MS);
        assert_eq!(
            h.line(t0 + 1093 * MS),
            "video: subscribed 1093 ms after the viewer joined (ms since join: offer sent 12, \
             answer applied 340, ICE connected 910, connected 1080)"
        );
    }

    #[test]
    fn test_only_the_first_time_of_a_phase_counts_and_missing_ones_show_a_dash() {
        let t0 = Instant::now();
        let mut h = Handshake::new(t0);
        h.mark(Phase::IceConnected, t0 + 500 * MS);
        // ICE reconnecting later does not move it
        h.mark(Phase::IceConnected, t0 + 4000 * MS);
        assert_eq!(
            h.line(t0 + 600 * MS),
            "video: subscribed 600 ms after the viewer joined (ms since join: offer sent -, \
             answer applied -, ICE connected 500, connected -)"
        );
    }

    /// On virtual time, so `now` is the same instant for both calls
    #[tokio::test(start_paused = true)]
    async fn test_shared_mark() {
        let shared = Handshake::shared(Instant::now());
        tokio::time::advance(25 * MS).await;
        mark(&shared, Phase::OfferSent);
        let line = shared.lock().unwrap().line(Instant::now());
        assert!(line.contains("offer sent 25,"), "{line}");
    }
}
