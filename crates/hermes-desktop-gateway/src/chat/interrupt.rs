//! `session.interrupt`: the desktop's Stop. It ends the session's running turn at once: the
//! call to the model is dropped, and the turn ends as any failed one does, with its prompt and
//! the reply streamed so far saved, its admission settled as failed (so no restart runs it
//! again) and one `message.complete` whose status is `interrupted`. The prompts waiting behind
//! it run as they would after any turn.
//!
//! The stop belongs to the turn that is running when it is sent (see `Hub::stop` in
//! `session.rs`): with no turn running it does nothing and still succeeds, a turn that is
//! saving its finished reply ends as it would have, and a second stop sent before the first
//! has taken effect wakes the same turn again. Every connection holding the gateway's one
//! credential may stop any session it can name.

use std::future::Future;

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

/// Runs `work`, the turn's call to the model, until it ends or `session`'s turn is stopped;
/// a stop drops it and fails with [`STOPPED`].
pub(super) async fn unless_stopped<T>(
    session: &LiveSession,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let stop = session.stop_signal();
    tokio::select! {
        biased;
        () = stop.notified() => Err(STOPPED.to_string()),
        done = work => done,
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
