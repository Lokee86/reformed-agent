//! `session/close` in the session manager: the session leaves the manager at
//! once, and a turn it was running ends as a cancelled turn.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use hermes_core::sync::MutexExt;

use super::{SessionManager, SessionState};

/// Turns still running in closed sessions: each session's running turn
/// number, until that turn ends.
#[derive(Default)]
pub(super) struct ClosedTurns(Mutex<HashMap<String, u64>>);

impl ClosedTurns {
    /// Whether turn `seq` was running when its session closed. Forgets it, as
    /// the turn is ending.
    pub(super) fn take(&self, session_id: &str, seq: u64) -> bool {
        let mut turns = self.0.lock_or_recover();
        let closed = turns.get(session_id) == Some(&seq);
        if closed {
            turns.remove(session_id);
        }
        closed
    }

    /// Whether the closed session's turn is still running.
    pub(super) fn contains(&self, session_id: &str) -> bool {
        self.0.lock_or_recover().contains_key(session_id)
    }
}

impl SessionManager {
    /// Remove a session for `session/close`; the removed state, or `None`
    /// for a session that does not exist or is already closed.
    ///
    /// A prompt that arrives later finds no session. The running turn, if
    /// any, keeps its number here, so it ends as a cancelled turn and
    /// [`Self::cancel_pending`] covers it.
    pub(crate) fn close_session(&self, session_id: &str) -> Option<SessionState> {
        let state = {
            let mut sessions = self.sessions.lock_or_recover();
            let state = sessions.remove(session_id)?;
            if let Some(seq) = state.turn_seq {
                self.closed_turns
                    .0
                    .lock_or_recover()
                    .insert(session_id.to_string(), seq);
            }
            state
        };
        // Prompts waiting out a cancelled turn wake and find no session.
        self.turn_ended.notify_waiters();
        Some(state)
    }

    /// Wait up to `limit` for the turn a closed session was running to end;
    /// whether it ended (or none was running).
    pub(crate) async fn wait_closed_turn(&self, session_id: &str, limit: Duration) -> bool {
        let ended = async {
            loop {
                let mut notified = std::pin::pin!(self.turn_ended.notified());
                notified.as_mut().enable();
                if !self.closed_turns.contains(session_id) {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(limit, ended).await.is_ok()
    }
}

#[cfg(test)]
mod tests;
