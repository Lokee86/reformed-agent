//! `session/close`: the editor is done with one session but keeps running.
//!
//! The session leaves the manager, so later prompts for it are refused, its
//! running turn is interrupted as by `session/cancel`, and the close answers
//! once that turn has ended (or after [`TURN_WAIT`]); a second close of the
//! session waits for the same turn. Closing a session that does not exist,
//! or is already closed, succeeds.

use std::time::Duration;

use serde_json::{json, Value};

use super::{param_str_any, params_obj, prompt_response_value, HermesAcpHandler};
use crate::events::AcpEvent;
use crate::protocol::{
    AcpRequest, AcpResponse, SessionCapabilities, SessionCapability, StopReason,
};
use crate::session::SessionPhase;

/// The session capabilities `initialize` advertises, `close` among them.
pub(super) const SESSION_CAPABILITIES: SessionCapabilities = SessionCapabilities {
    close: Some(SessionCapability {}),
    fork: Some(SessionCapability {}),
    list: Some(SessionCapability {}),
    resume: Some(SessionCapability {}),
};

/// How long a close waits for the session's interrupted turn to end.
const TURN_WAIT: Duration = Duration::from_secs(10);

impl HermesAcpHandler {
    pub(super) async fn close_session(&self, request: AcpRequest) -> AcpResponse {
        self.close_session_within(request, TURN_WAIT).await
    }

    async fn close_session_within(&self, request: AcpRequest, limit: Duration) -> AcpResponse {
        let session_id = params_obj(&request.params)
            .and_then(|p| param_str_any(p, &["sessionId", "session_id"]));
        let Some(session_id) = session_id else {
            return AcpResponse::error(
                request.id,
                -32602,
                "Missing session_id/sessionId for session/close",
            );
        };
        let closed = self.session_manager.close_session(session_id);
        if let (Some(state), Some(executor)) = (&closed, &self.prompt_executor) {
            if state.turn_seq.is_some() {
                executor.cancel_prompt(state);
            }
        }
        // Also when another close removed the session: its turn may still run.
        if !self
            .session_manager
            .wait_closed_turn(session_id, limit)
            .await
        {
            tracing::warn!("ACP session {} still busy on close", session_id);
        }
        if closed.is_some() {
            tracing::info!("Closed ACP session {}", session_id);
        }
        AcpResponse::success(request.id, json!({}))
    }

    /// Answer a prompt whose turn `seq` failed with `err`. A turn that a
    /// cancel or a close covers is cancelled, not failed: it reports no error.
    pub(super) fn turn_failed(
        &self,
        id: Option<Value>,
        session_id: &str,
        seq: u64,
        err: String,
    ) -> AcpResponse {
        // Pushed before the turn ends, so never after a close's answer.
        if !self.session_manager.cancel_pending(session_id) {
            self.event_sink.push(AcpEvent::error(session_id, &err));
        }
        if self
            .session_manager
            .finish_turn(session_id, seq, SessionPhase::Failed)
        {
            return AcpResponse::success(id, prompt_response_value(StopReason::Cancelled, None));
        }
        AcpResponse::error(id, -32000, err)
    }
}

#[cfg(test)]
mod tests;
