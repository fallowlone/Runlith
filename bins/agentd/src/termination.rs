//! Termination-signal intake for the production daemon (unix).
//!
//! `kill <agentd>`, a service-manager stop and a terminal hangup all arrive as
//! SIGTERM, SIGHUP or SIGINT. With the default disposition they end the
//! process at once, skipping the wind-down that cancels in-flight provider
//! runs, so the supervised provider groups lose their supervisor. Receiving
//! the signal here turns it into the same orderly stop an IPC request
//! produces. SIGKILL cannot be handled; the provider-side orphan guard
//! (`runner::OrphanGuard`) covers that case.

use std::io;

use tokio::signal::unix::{signal, Signal, SignalKind};

/// Installed handlers for the signals that request an orderly stop.
pub(crate) struct TerminationSignals {
    terminate: Signal,
    hangup: Signal,
    interrupt: Signal,
}

impl TerminationSignals {
    /// Registers the handlers. Signals delivered after this call are queued
    /// until [`TerminationSignals::recv`] observes them.
    pub(crate) fn install() -> io::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    /// Resolves with the name of the first termination signal received.
    pub(crate) async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.hangup.recv() => "SIGHUP",
            _ = self.interrupt.recv() => "SIGINT",
        }
    }
}
