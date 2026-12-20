//! Restart backoff policy and deterministic clock seam for the child engine supervisor.

use std::sync::mpsc::Receiver;
use std::time::Duration;
use std::time::Instant;

use super::Event;

/// Initial restart delay; each quick failure doubles it up to `CAP`.
const BASE: Duration = Duration::from_secs(1);
const CAP: Duration = Duration::from_secs(30);
/// Runs lasting at least this long reset the quick-failure streak.
const STABLE: Duration = Duration::from_secs(30);
/// Consecutive quick failures before stopping restarts.
const MAX_QUICK: u32 = 7;

/// Clock seam allowing deterministic backoff tests without real sleeps.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> Duration;
    fn wait(&self, events: &Receiver<Event>, delay: Duration) -> Option<Event>;
}

/// Wall-clock implementation backed by `Instant`.
pub struct SystemClock(pub Instant);

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }

    fn wait(&self, events: &Receiver<Event>, delay: Duration) -> Option<Event> {
        let end = Instant::now() + delay;
        loop {
            match events.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(Event::Stop) => return Some(Event::Stop),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }
}

/// Restart decision returned by `Policy::after_exit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Retry(Duration),
    GiveUp { failures: u32 },
}

/// Exponential backoff policy with stable-run reset and bounded quick-failure streak.
#[derive(Debug, Default)]
pub struct Policy {
    quick: u32,
}

impl Policy {
    /// Decides whether to retry after a child ran for `ran_for` before exiting unexpectedly.
    pub fn after_exit(&mut self, ran_for: Duration) -> Decision {
        if ran_for >= STABLE {
            self.quick = 0;
        }
        self.quick += 1;
        if self.quick >= MAX_QUICK {
            return Decision::GiveUp {
                failures: self.quick,
            };
        }
        let factor = 2_u32.pow(self.quick - 1);
        Decision::Retry((BASE * factor).min(CAP))
    }
}
