//! WebSocket liveness: a ping every [`PING_INTERVAL`], and the connection closed if no pong
//! came for [`PONG_TIMEOUT`]. A browser answers pings by itself, and so does the streamer's
//! client while it reads. A peer whose network vanished sends no FIN: without this the server
//! never notices (it writes nothing to a viewer once the call is set up), the viewer's place
//! stays taken, and the streamer never gets ViewerLeft. The TCP keepalive on the accepted
//! sockets (see `limits`) catches the same at the transport, more slowly.

use std::time::Duration;
use tokio::time::{Instant, Interval, MissedTickBehavior};

pub const PING_INTERVAL: Duration = Duration::from_secs(20);
pub const PONG_TIMEOUT: Duration = Duration::from_secs(45);

/// How often to ping, and how long to wait for a pong (shortened by tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepaliveTiming {
    pub ping_every: Duration,
    pub pong_within: Duration,
}

impl Default for KeepaliveTiming {
    fn default() -> Self {
        Self {
            ping_every: PING_INTERVAL,
            pong_within: PONG_TIMEOUT,
        }
    }
}

/// What to do at a keepalive tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    Ping,
    /// No pong for too long: close the connection
    Dead,
}

/// One connection's keepalive.
pub struct Keepalive {
    timing: KeepaliveTiming,
    ticks: Interval,
    last_pong: Instant,
}

impl Keepalive {
    /// From now; the first ping one interval later.
    pub fn new(timing: KeepaliveTiming) -> Self {
        let now = Instant::now();
        let mut ticks = tokio::time::interval_at(now + timing.ping_every, timing.ping_every);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            timing,
            ticks,
            last_pong: now,
        }
    }

    /// Waits for the next tick: a ping is due, or the peer is gone. Cancel safe (select!).
    pub async fn tick(&mut self) -> Tick {
        let now = self.ticks.tick().await;
        if now.saturating_duration_since(self.last_pong) >= self.timing.pong_within {
            Tick::Dead
        } else {
            Tick::Ping
        }
    }

    /// A pong came.
    pub fn pong(&mut self) {
        self.last_pong = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn timing() -> KeepaliveTiming {
        KeepaliveTiming {
            ping_every: 20 * MS,
            pong_within: 45 * MS,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_pings_then_dead_without_a_pong() {
        let mut k = Keepalive::new(timing());
        let start = Instant::now();
        assert_eq!(k.tick().await, Tick::Ping);
        assert_eq!(start.elapsed(), 20 * MS);
        assert_eq!(k.tick().await, Tick::Ping);
        // 60 ms since the last pong (the start): over 45
        assert_eq!(k.tick().await, Tick::Dead);
        assert_eq!(start.elapsed(), 60 * MS);
    }

    #[tokio::test(start_paused = true)]
    async fn test_dead_exactly_at_the_limit_from_the_last_pong() {
        // A tick that falls on the limit (the WebSocket test's timing in `viewer`)
        let mut k = Keepalive::new(KeepaliveTiming {
            ping_every: 100 * MS,
            pong_within: 300 * MS,
        });
        let start = Instant::now();
        assert_eq!(k.tick().await, Tick::Ping);
        assert_eq!(k.tick().await, Tick::Ping);
        assert_eq!(k.tick().await, Tick::Dead);
        assert_eq!(start.elapsed(), 300 * MS);
        // 1 ms after that tick, a pong: the next ones are at 99, 199 and 299 ms from it
        tokio::time::advance(MS).await;
        k.pong();
        for _ in 0..3 {
            assert_eq!(k.tick().await, Tick::Ping);
        }
        assert_eq!(start.elapsed(), 600 * MS);
        assert_eq!(k.tick().await, Tick::Dead);
    }

    #[tokio::test(start_paused = true)]
    async fn test_pongs_keep_it_alive() {
        let mut k = Keepalive::new(timing());
        for _ in 0..50 {
            assert_eq!(k.tick().await, Tick::Ping);
            k.pong();
        }
    }
}
