//! Orderly stop on SIGTERM (systemd's stop) or SIGINT: every WebSocket closes with
//! [`common::CLOSE_SERVER_SHUTTING_DOWN`], the listeners stop accepting, and what is still open
//! gets [`DRAIN_TIMEOUT`] to finish.

use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

/// How long open connections and WebSockets get to finish once stopping.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Tells every WebSocket task that the server is stopping, and knows when they have all ended.
#[derive(Clone)]
pub struct Shutdown(Arc<watch::Sender<bool>>);

impl Shutdown {
    pub fn new() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }

    /// For one WebSocket task, held until it ends.
    pub fn listener(&self) -> Stopping {
        Stopping(self.0.subscribe())
    }

    pub fn begin(&self) {
        self.0.send_replace(true);
    }

    /// WebSocket tasks still running.
    pub fn open_sockets(&self) -> usize {
        self.0.receiver_count()
    }

    /// Resolves once every [`Stopping`] is dropped, that is, every WebSocket task has ended.
    pub async fn sockets_closed(&self) {
        self.0.closed().await;
    }
}

/// One WebSocket task's view of the stop.
pub struct Stopping(watch::Receiver<bool>);

impl Stopping {
    /// Resolves once the server is stopping, at once if it already is. Cancel-safe.
    pub async fn wait(&mut self) {
        if self.0.wait_for(|stopping| *stopping).await.is_err() {
            // The sender lives as long as the server: never close a socket for its absence
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_a_listener_wakes_when_stopping_begins() {
        let shutdown = Shutdown::new();
        let mut listener = shutdown.listener();
        let waiting = tokio::spawn(async move { listener.wait().await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        shutdown.begin();
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("woken")
            .expect("task");
    }

    #[tokio::test]
    async fn test_a_listener_made_after_the_stop_wakes_at_once() {
        // A WebSocket upgraded while stopping still closes with the reason
        let shutdown = Shutdown::new();
        shutdown.begin();
        let mut listener = shutdown.listener();
        tokio::time::timeout(Duration::from_secs(1), listener.wait())
            .await
            .expect("woken at once");
    }

    #[tokio::test]
    async fn test_sockets_closed_waits_for_every_listener() {
        let shutdown = Shutdown::new();
        let first = shutdown.listener();
        let second = shutdown.listener();
        assert_eq!(shutdown.open_sockets(), 2);
        drop(first);
        let pending = tokio::time::timeout(Duration::from_millis(50), shutdown.sockets_closed());
        assert!(pending.await.is_err(), "one socket still open");
        drop(second);
        tokio::time::timeout(Duration::from_secs(1), shutdown.sockets_closed())
            .await
            .expect("all closed");
    }
}
