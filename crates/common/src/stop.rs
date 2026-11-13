//! The signals that stop both programs in order: SIGINT (Ctrl+C) and SIGTERM (systemd's stop,
//! `kill`).

use std::io;
use tokio::signal::unix::{Signal, SignalKind, signal};

/// SIGINT and SIGTERM, handled from the moment they are installed: neither ends the process
/// abruptly any more, even one started with SIGINT ignored (a background job of a script).
pub struct StopSignals {
    interrupt: Signal,
    terminate: Signal,
}

impl StopSignals {
    /// Needs a tokio runtime.
    pub fn install() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    /// Waits for the next stop signal and returns its name. Cancel-safe (for `select!`).
    pub async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn test_sigterm_is_received_not_fatal() {
        let mut signals = StopSignals::install().expect("install");
        // SAFETY: raise only sends a signal to this process; the handler above catches it
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        let name = tokio::time::timeout(Duration::from_secs(1), signals.recv())
            .await
            .expect("received");
        assert_eq!(name, "SIGTERM");
    }
}
