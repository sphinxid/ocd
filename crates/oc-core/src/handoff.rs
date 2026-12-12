//! `ServerHandoff` (`codemode/handoff-signal.ts`, 2.4.5, #68329): "this server is handing its Code Mode scripts to
//! the next one". The persistent PTY handoff endpoint raises it; with `full_codemode` on, a step interrupted while it
//! is active is left unsettled like a crash, a call that only ended interrupted doesn't stop its siblings, and no new
//! full script starts (2.4.6).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The process daemon's ticket lifetime; a Code Mode handoff lasts as long as the ticket it replaces.
pub const TTL: Duration = Duration::from_secs(120);

/// `ServerHandoff`: "this server is handing its Code Mode scripts to the next one". Separate from the PTY service's
/// `handoff_prepared`, which only says a daemon ticket was issued.
pub struct ServerHandoff {
    ttl: Duration,
    epoch: Instant,
    /// Milliseconds after `epoch` the signal expires at; 0 when cleared.
    expires_at: AtomicU64,
}

impl Default for ServerHandoff {
    fn default() -> Self {
        ServerHandoff::new(TTL)
    }
}

impl ServerHandoff {
    pub fn new(ttl: Duration) -> Self {
        ServerHandoff { ttl, epoch: Instant::now(), expires_at: AtomicU64::new(0) }
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64 + 1
    }

    /// Starts a handoff whose signal stays active until it expires or is cleared.
    pub fn begin(&self) {
        self.expires_at.store(self.now() + self.ttl.as_millis() as u64, Ordering::SeqCst);
    }

    pub fn clear(&self) {
        self.expires_at.store(0, Ordering::SeqCst);
    }

    pub fn active(&self) -> bool {
        self.now() < self.expires_at.load(Ordering::SeqCst)
    }
}

