//! `session.interrupt`: the desktop's Stop. It ends the session's running turn within
//! [`GRACE`]: the agent is asked to stop where it can keep what it did (between the model's
//! chunks, or once its tools return; a running command is ended, see `tools.rs`), and the
//! turn's messages, its tools' calls and results included, are saved with the prompt. An agent
//! that has not stopped by then (a model call that has not answered, another tool still
//! running) is dropped, and the turn ends as any failed one does, with its prompt and the reply
//! streamed so far saved. Either way its admission is settled as failed (so no restart runs it
//! again) and it sends one `message.complete` whose status is `interrupted`. The prompts
//! waiting behind it run as they would after any turn.
//!
//! The stop belongs to the turn that is running when it is sent (see `Hub::stop` in
//! `session.rs`): with no turn running it does nothing and still succeeds, a turn that is
//! saving its finished reply ends as it would have, and a second stop sent before the first
//! has taken effect wakes the same turn again. Every connection holding the gateway's one
//! credential may stop any session it can name.

use std::future::Future;
use std::time::Duration;

use hermes_agent::InterruptController;
use serde_json::{json, Value};

use super::{ready, Chat, Handler, LiveSession, RpcError, INVALID_PARAMS, SESSION_NOT_FOUND};

pub(super) const METHODS: &[(&str, Handler)] =
    &[("session.interrupt", |r| ready(r.chat.interrupt(&r.params)))];

/// What a turn's failure begins with when the turn was stopped; the reason a save failed
/// after it may follow.
pub(super) const STOPPED: &str = "interrupted";

impl Chat {
    /// Stops session `session_id`'s running turn, if one runs.
    fn interrupt(&self, params: &serde_json::Map<String, Value>) -> Result<Value, RpcError> {
        let Some(Value::String(id)) = params.get("session_id") else {
            return Err((INVALID_PARAMS, "session_id must be a string".into()));
        };
        let session = self.lock_sessions().get(id).cloned();
        session
            .ok_or_else(|| (SESSION_NOT_FOUND, "session not found".into()))?
            .interrupt();
        Ok(json!({"ok": true}))
    }
}

/// How long a stopped agent has to end where it can keep what it did. Ending runs its session
/// end (the memory flush), which on a loaded machine took over 300 ms.
const GRACE: Duration = Duration::from_secs(1);

/// Runs `work`, the turn's agent run, until it ends or `session`'s turn is stopped. A stop
/// interrupts the agent through `agent` and gives it [`GRACE`] to return what it did; otherwise
/// `work` is dropped and fails with [`STOPPED`].
pub(super) async fn unless_stopped<T>(
    session: &LiveSession,
    agent: &InterruptController,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let stop = session.stop_signal();
    tokio::pin!(work);
    tokio::select! {
        biased;
        () = stop.notified() => {}
        done = &mut work => return done,
    }
    agent.interrupt(None);
    match tokio::time::timeout(GRACE, work).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(_)) | Err(_) => Err(STOPPED.to_string()),
    }
}

/// The `message.complete` payload of a turn that failed with `error`, when the error is
/// [`STOPPED`] alone or followed by ` (<why the save failed>)`, as `Turn::ask` writes it: what
/// streamed, and that reason whole as the warning.
pub(super) fn stopped(error: &str, streamed: &str) -> Option<Value> {
    let rest = error.strip_prefix(STOPPED)?;
    let warning = match rest {
        "" => None,
        _ => {
            let warning = rest.strip_prefix(" (")?.strip_suffix(')')?;
            warning.strip_prefix("the prompt was not saved: ")?;
            Some(warning)
        }
    };
    let mut payload =
        json!({"text": streamed, "status": "interrupted", "partial": !streamed.is_empty()});
    if let Some(warning) = warning {
        payload["warning"] = warning.into();
    }
    Some(payload)
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn interrupt_rejects_missing_or_non_string_session_id() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.yaml"), "model:\n  default: mock\n").unwrap();
        let config = hermes_config::load_config(home.path().to_str()).unwrap();
        let chat = Chat::new(config);
        let empty = serde_json::Map::new();
        assert_eq!(
            chat.interrupt(&empty).unwrap_err(),
            (INVALID_PARAMS, "session_id must be a string".to_string())
        );
        let non_string = json!({"session_id": 7}).as_object().unwrap().clone();
        assert_eq!(
            chat.interrupt(&non_string).unwrap_err(),
            (INVALID_PARAMS, "session_id must be a string".to_string())
        );
    }
}
