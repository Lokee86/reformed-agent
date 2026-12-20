//! Resume a recorded submission without ever sending its prompt a second time.
//! The gateway is authoritative for its transcript and admission status.
use std::path::{Path, PathBuf};

use hermes_config::loader::{
    create_new_owner_only_text, read_regular_file_no_follow, remove_file_no_follow, NoFollowRead,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::chat::{ChatState, Role, SubmitState};
use crate::client::Client;

#[cfg(test)]
mod tests;

#[derive(Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Interrupted {
    session_id: String,
    input_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gateway_epoch: Option<String>,
}

const READ_ERROR: &str = "Could not verify the previous turn. A tool may already have run. Check the saved turn in this profile before reconnecting.";
const RESUME_ERROR: &str = "Could not confirm the previous session. A tool may already have run. Reconnect to check again.";
const UNKNOWN: &str = "Delivery unknown. A tool may already have run.";

impl Interrupted {
    pub(super) fn capture(state: &SubmitState) -> Option<Self> {
        match state {
            SubmitState::Submitting {
                session_id, op_id, ..
            }
            | SubmitState::Streaming {
                session_id, op_id, ..
            }
            | SubmitState::Uncertain {
                session_id, op_id, ..
            } => Some(Self {
                session_id: session_id.clone(),
                input_id: op_id.clone(),
                gateway_epoch: None,
            }),
            _ => None,
        }
    }

    /// An error keeps the handle of a small regular file that is not a valid record.
    fn read(path: &Path) -> Result<Option<(Self, NoFollowRead)>, Option<NoFollowRead>> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(meta) if meta.is_file() && meta.len() <= 512 => {}
            _ => return Err(None),
        }
        let file = read_regular_file_no_follow(path).map_err(|_| None)?;
        let Ok(saved) = serde_json::from_str::<Self>(&file.content) else {
            return Err(Some(file));
        };
        for id in [&saved.session_id, &saved.input_id]
            .into_iter()
            .chain(saved.gateway_epoch.as_ref())
        {
            if id.is_empty()
                || id.len() > 128
                || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(Some(file));
            }
        }
        Ok(Some((saved, file)))
    }

    pub(super) fn save(self, path: &Path) -> Result<Record, &'static str> {
        let data = serde_json::to_string(&self).map_err(|_| READ_ERROR)?;
        let file = create_new_owner_only_text(path, data)
            .map_err(|_| "Could not record the turn. Check the profile folder before sending.")?;
        Ok(Record { saved: self, file })
    }
}

/// Retain the handle whilst the outcome is unknown. A second exit, even
/// without Drop, must leave the same turn available to the next window.
pub(super) struct Record {
    saved: Interrupted,
    file: NoFollowRead,
}

impl Record {
    /// The same live file with the same text, so also the same parsed record.
    /// An unreadable record held for dismissal is checked the same way.
    fn verify(&self, path: &Path) -> Result<NoFollowRead, &'static str> {
        match Interrupted::read(path) {
            Ok(Some((_, file))) | Err(Some(file)) if self.file.same_record(&file) => Ok(file),
            _ => Err(READ_ERROR),
        }
    }
}

impl super::BridgeState {
    pub(super) fn save_turn(&mut self) -> Result<(), &'static str> {
        let Some(path) = &self.recovery_path else {
            return Ok(());
        };
        if let Some(record) = &self.record {
            record.verify(path)?;
        } else if let Some(mut turn) = Interrupted::capture(self.chat.submit_state()) {
            if self.ownership == crate::engine::GatewayOwnership::SharedPersistent {
                turn.gateway_epoch = Some(self.last_replay_epoch.clone().ok_or(READ_ERROR)?);
            }
            self.record = Some(turn.save(path)?);
        }
        Ok(())
    }

    pub(super) fn retire_record(&mut self) -> bool {
        let (Some(record), Some(path)) = (&self.record, &self.recovery_path) else {
            return true;
        };
        let removed = record
            .verify(path)
            .and_then(|file| remove_file_no_follow(path, file).map_err(|_| READ_ERROR));
        // Another window can settle and retire the very same turn first.
        // Absence is harmless here, but a replacement must remain untouched.
        if removed.is_err()
            && !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            self.chat.restore_interruption(record.saved.input_id.clone(), None, String::new(),
                "The saved turn changed or could not be cleared. Check the profile before sending again.");
            return false;
        }
        self.record = None;
        true
    }

    /// A record the gateway cannot resume stays until the user dismisses its
    /// warning. Nothing about its turn is known, so nothing is sent again.
    pub(super) fn hold_unresumable(&mut self, lost: Option<Record>) {
        if let Some(record) = &lost {
            let input = record.saved.input_id.clone();
            self.chat
                .restore_interruption(input, None, String::new(), UNKNOWN);
        }
        self.record = lost;
    }

    pub(super) fn retire_if_settled(&mut self) {
        if self.record.as_ref().is_some_and(|record| {
            self.chat.session_id() == Some(record.saved.session_id.as_str())
                && self.chat.replay_epoch() == record.saved.gateway_epoch.as_deref()
        }) && matches!(
            self.chat.submit_state(),
            SubmitState::Idle | SubmitState::Failed { .. }
        ) {
            self.retire_record();
        }
    }
}

#[derive(Deserialize)]
struct Snapshot {
    session_id: String,
    replay_epoch: String,
    messages: Vec<Message>,
    pending: Vec<Admission>,
    #[serde(default)]
    last_sequence: u64,
    submission: Option<Receipt>,
}

#[derive(Deserialize)]
struct Receipt {
    input_id: String,
    admission_id: String,
    #[serde(rename = "ref")]
    reference: SessionRef,
    status: String,
    outcome: Option<String>,
    error: Option<String>,
    unsaved_reply: Option<String>,
}

#[derive(Deserialize)]
struct SessionRef {
    session_id: String,
}

#[derive(Deserialize)]
struct Message {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct Admission {
    admission_id: String,
    input_id: Option<String>,
    status: String,
    text: String,
    streamed_text: Option<String>,
    #[serde(default)]
    streamed_truncated: bool,
}

/// A response to the existing session.resume RPC. Keep the file handle until
/// the matching run, epoch and request own the reply.
pub(super) struct Recovery {
    path: PathBuf,
    saved: Interrupted,
    file: NoFollowRead,
    snapshot: Snapshot,
}

/// How a window opens. A new session can hold a record that cannot be
/// resumed: only the user's dismissal of its warning retires it.
pub(super) enum Found {
    New(Option<Record>),
    Resume(Box<Recovery>),
}

impl Recovery {
    pub(super) fn fetch(path: PathBuf, client: &Client) -> Result<Found, &'static str> {
        let (saved, file) = match Interrupted::read(&path) {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(Found::New(None)),
            // Only a small regular file is held, so its dismissal can remove it.
            Err(Some(file)) => {
                let saved = Interrupted::default();
                return Ok(Found::New(Some(Record { saved, file })));
            }
            Err(None) => return Err(READ_ERROR),
        };
        let reply = client
            .request::<Snapshot>(
                "session.resume",
                json!({
                    "session_id": saved.session_id,
                    "submission_id": saved.input_id,
                }),
            )
            .wait();
        let snapshot = match reply {
            // The gateway holds neither the session nor a saved row of it, so
            // it can never confirm this turn. Any other failure may pass.
            Err(crate::client::Error::Rpc {
                code: 4001,
                message,
            }) if message == "session_not_found" => {
                return Ok(Found::New(Some(Record { saved, file })));
            }
            reply => reply.map_err(|_| RESUME_ERROR)?,
        };
        Ok(Found::Resume(Box::new(Self {
            path,
            saved,
            file,
            snapshot,
        })))
    }

    pub(super) fn apply(
        self,
        chat: &mut ChatState,
        run: u64,
        epoch: &str,
        request: &str,
    ) -> Option<Record> {
        if !chat.owns_open(run, epoch, request) {
            return None;
        }
        let Self {
            path,
            saved,
            file,
            mut snapshot,
        } = self;
        let record = Record { saved, file };
        let admission = match snapshot.matching_admission(&record.saved, epoch) {
            Ok(admission) => admission,
            Err(reason) => {
                chat.on_session_created(run, epoch, request, Err(reason.into()));
                return None;
            }
        };
        if record.verify(&path).is_err() {
            chat.on_session_created(run, epoch, request, Err(READ_ERROR.into()));
            return None;
        }
        chat.on_session_created(run, epoch, request, Ok(record.saved.session_id.clone()));
        snapshot.restore(chat, &record.saved, admission);
        Some(record)
    }
}

impl Snapshot {
    fn matching_admission(
        &mut self,
        saved: &Interrupted,
        epoch: &str,
    ) -> Result<Option<Admission>, &'static str> {
        let mut matching = self
            .pending
            .drain(..)
            .filter(|a| a.input_id.as_ref() == Some(&saved.input_id));
        let admission = matching.next();
        if self.session_id != saved.session_id
            || self.replay_epoch != epoch
            || matching.next().is_some()
            || self.submission.as_ref().is_some_and(|r| {
                r.input_id != saved.input_id
                    || r.reference.session_id != saved.session_id
                    || r.admission_id.is_empty()
                    || admission
                        .as_ref()
                        .is_some_and(|a| a.admission_id != r.admission_id)
            })
        {
            return Err(RESUME_ERROR);
        }
        Ok(admission)
    }

    fn restore(self, chat: &mut ChatState, saved: &Interrupted, admission: Option<Admission>) {
        for message in self.messages {
            let role = match message.role.as_str() {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                _ => continue,
            };
            chat.restore_message(role, message.content);
        }
        // Even an uncertain outcome has a cursor. Replaying its history
        // on reconnect would duplicate messages already restored here.
        chat.restore_sequence(self.last_sequence);
        let same_gateway = saved.gateway_epoch.as_deref() == Some(&self.replay_epoch);
        if same_gateway
            && admission.is_none()
            && self
                .submission
                .is_some_and(|receipt| receipt.restore_terminal(chat))
        {
            return;
        }
        match admission {
            Some(a) if matches!(a.status.as_str(), "unknown" | "queued" | "started") => {
                let active = same_gateway && a.status != "unknown" && !a.admission_id.is_empty();
                chat.restore_interruption(
                    saved.input_id.clone(),
                    Some(a.admission_id.clone()),
                    a.text,
                    "The window closed during this turn. A tool may already have run.",
                );
                if active {
                    let prefix = a.streamed_text.as_deref().filter(|_| a.status == "started");
                    chat.resume_running_turn(&a.admission_id, prefix, a.streamed_truncated);
                }
            }
            _ => chat.restore_interruption(saved.input_id.clone(), None, String::new(), UNKNOWN),
        }
    }
}

impl Receipt {
    fn restore_terminal(self, chat: &mut ChatState) -> bool {
        if self.status != "terminal" {
            return false;
        }
        match self.outcome.as_deref() {
            Some("completed") => {
                if self.error.as_deref() == Some("reply_not_saved") {
                    let reply = self.unsaved_reply.filter(|s| !s.is_empty());
                    let recovered = reply.is_some();
                    if let Some(text) = reply {
                        chat.restore_message(Role::Assistant, text);
                    }
                    chat.warn_unsaved_reply(recovered);
                }
            }
            Some("failed") => {
                chat.mark_submit_failed("The previous turn failed. A tool may already have run.")
            }
            _ => return false,
        }
        true
    }
}
