//! Pure conversation state model for Reformed Agent Desktop (D3b).
//!
//! Independent of egui and gateway transport details so every lifecycle, replay,
//! streaming and submission invariant is deterministic and unit-testable.

use std::collections::VecDeque;

use crate::session_controls::SessionDefaultsState;

mod defaults;
mod events;
mod types;
use types::can_submit_pair;
pub use types::*;

#[derive(Debug, Clone)]
pub struct ChatState {
    lifecycle: SessionLifecycle,
    active_run: u64,
    known_session: Option<(String, String)>,
    pending_create: Option<(String, String)>,
    last_seq: u64,
    replay_target_seq: u64,
    replay_zero_progress_retried: bool,
    transcript: VecDeque<ChatMessage>,
    max_messages: usize,
    max_message_bytes: usize,
    active_assistant_id: Option<String>,
    clipped_assistant_id: Option<String>,
    completed_admissions: VecDeque<String>,
    seen_admissions: VecDeque<String>,
    prior_admissions: VecDeque<String>,
    dismissed_admissions: VecDeque<String>,
    confirmed_ops: VecDeque<String>,
    composer: String,
    submit: SubmitState,
    last_error: Option<String>,
    id_prefix: String,
    next_id: u64,
    confirmed_seq: u64,
    confirmed_prompt: Option<String>,
    defaults: SessionDefaultsState,
}

impl Default for ChatState {
    fn default() -> Self {
        Self::with_max_messages(MAX_TRANSCRIPT_MESSAGES)
    }
}

impl ChatState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_messages(max_messages: usize) -> Self {
        Self::with_limits(max_messages, MAX_MESSAGE_BYTES)
    }

    pub fn with_limits(max_messages: usize, max_message_bytes: usize) -> Self {
        Self {
            lifecycle: SessionLifecycle::Disconnected,
            active_run: 0,
            known_session: None,
            pending_create: None,
            last_seq: 0,
            replay_target_seq: 0,
            replay_zero_progress_retried: false,
            transcript: VecDeque::new(),
            max_messages: max_messages.max(1),
            max_message_bytes: max_message_bytes.max(1),
            active_assistant_id: None,
            clipped_assistant_id: None,
            completed_admissions: VecDeque::new(),
            seen_admissions: VecDeque::new(),
            prior_admissions: VecDeque::new(),
            dismissed_admissions: VecDeque::new(),
            confirmed_ops: VecDeque::new(),
            composer: String::new(),
            submit: SubmitState::Idle,
            last_error: None,
            id_prefix: "desktop".to_owned(),
            next_id: 0,
            confirmed_seq: 0,
            confirmed_prompt: None,
            defaults: SessionDefaultsState::default(),
        }
    }

    pub fn with_id_prefix(mut self, prefix: String) -> Self {
        if !prefix.is_empty() {
            self.id_prefix = prefix;
        }
        self
    }

    pub fn lifecycle(&self) -> &SessionLifecycle {
        &self.lifecycle
    }

    pub fn submit_state(&self) -> &SubmitState {
        &self.submit
    }

    pub fn session_id(&self) -> Option<&str> {
        self.known_session.as_ref().map(|(id, _)| id.as_str())
    }

    pub fn replay_epoch(&self) -> Option<&str> {
        self.known_session.as_ref().map(|(_, epoch)| epoch.as_str())
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn transcript(&self) -> &VecDeque<ChatMessage> {
        &self.transcript
    }

    pub fn composer(&self) -> &str {
        &self.composer
    }

    pub fn set_composer(&mut self, text: impl Into<String>) {
        self.composer = text.into();
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn can_submit(&self) -> bool {
        can_submit_pair(&self.lifecycle, &self.submit)
    }

    pub fn snapshot(&self) -> ChatSnapshot {
        ChatSnapshot {
            lifecycle: self.lifecycle.clone(),
            submit: self.submit.clone(),
            transcript: self.transcript.iter().cloned().collect(),
            last_seq: self.last_seq,
            last_error: self.last_error.clone(),
            confirmed_seq: self.confirmed_seq,
            confirmed_prompt: self.confirmed_prompt.clone(),
            defaults: self.defaults.clone(),
        }
    }

    fn alloc_id(&mut self, tag: &str) -> String {
        self.next_id += 1;
        format!("{}-{tag}-{:016x}", self.id_prefix, self.next_id)
    }

    pub(crate) fn restore_sequence(&mut self, sequence: u64) {
        self.last_seq = sequence;
    }

    pub(crate) fn mark_submit_failed(&mut self, reason: &str) {
        self.last_error = Some(reason.into());
        self.submit = SubmitState::Failed {
            reason: reason.into(),
        };
    }

    pub(crate) fn begin_replay(
        &mut self,
        run: u64,
        session_id: String,
        epoch: String,
    ) -> ChatEffect {
        let request_id = self.alloc_id("rpl");
        self.lifecycle = SessionLifecycle::Replaying {
            run,
            session_id: session_id.clone(),
            epoch: epoch.clone(),
            request_id: request_id.clone(),
        };
        ChatEffect::ReplayEvents {
            run,
            session_id,
            epoch,
            last_seen: self.last_seq,
            request_id,
        }
    }

    /// Handles a gateway connection for `run` with `epoch`.
    ///
    /// Enforces Invariants A (one active create), B (reconnect != create) and epoch invalidation.
    pub fn on_connected(&mut self, run: u64, epoch: String) -> Option<ChatEffect> {
        if run == 0 || run < self.active_run {
            return None;
        }
        match &self.lifecycle {
            SessionLifecycle::CreatingSession {
                run: cur_run,
                epoch: cur_epoch,
                ..
            }
            | SessionLifecycle::Replaying {
                run: cur_run,
                epoch: cur_epoch,
                ..
            }
            | SessionLifecycle::Ready {
                run: cur_run,
                epoch: cur_epoch,
                ..
            } if *cur_run == run && *cur_epoch == epoch => return None,
            _ => {}
        }

        self.active_run = run;
        self.last_error = None;

        if let Some((session_id, known_epoch)) = self.known_session.clone() {
            if known_epoch == epoch {
                self.mark_stale_run_submission_uncertain(
                    run,
                    "Connection changed before reply was confirmed.".to_owned(),
                );
                return Some(self.begin_replay(run, session_id, epoch));
            }
            self.invalidate_for_new_epoch();
        }

        let request_id = match &self.pending_create {
            Some((pending_epoch, pending_id)) if pending_epoch == &epoch => pending_id.clone(),
            _ => {
                let id = self.alloc_id("crt");
                self.pending_create = Some((epoch.clone(), id.clone()));
                id
            }
        };
        self.lifecycle = SessionLifecycle::CreatingSession {
            run,
            epoch: epoch.clone(),
            request_id: request_id.clone(),
        };
        Some(ChatEffect::CreateSession {
            run,
            epoch,
            request_id,
        })
    }

    /// Invalidates any prior run's active session lifecycle immediately when a newer run is
    /// selected, preventing stale replies from mutating state before the new run connects.
    pub fn on_run_selected(&mut self, run: u64) {
        if run == 0 || run == self.active_run {
            return;
        }
        self.active_run = run;
        self.lifecycle = SessionLifecycle::Disconnected;
        self.mark_stale_run_submission_uncertain(
            run,
            "Engine restarted before reply was confirmed.".to_owned(),
        );
    }

    fn invalidate_for_new_epoch(&mut self) {
        self.known_session = None;
        self.pending_create = None;
        self.last_seq = 0;
        self.replay_target_seq = 0;
        self.replay_zero_progress_retried = false;
        self.transcript.clear();
        self.active_assistant_id = None;
        self.clipped_assistant_id = None;
        self.completed_admissions.clear();
        self.seen_admissions.clear();
        self.prior_admissions.clear();
        self.dismissed_admissions.clear();
        self.confirmed_ops.clear();
        self.submit = SubmitState::Idle;
        self.defaults = SessionDefaultsState::default();
    }

    fn mark_stale_run_submission_uncertain(&mut self, new_run: u64, reason: String) {
        let next = match &self.submit {
            SubmitState::Submitting {
                op_id,
                run,
                session_id,
                epoch,
                prompt,
            } if *run != new_run => Some(SubmitState::Uncertain {
                op_id: op_id.clone(),
                session_id: session_id.clone(),
                epoch: epoch.clone(),
                prompt: prompt.clone(),
                admission_id: None,
                reason,
            }),
            SubmitState::Streaming {
                op_id,
                run,
                session_id,
                epoch,
                prompt,
                admission_id,
            } if *run != new_run => Some(SubmitState::Uncertain {
                op_id: op_id.clone(),
                session_id: session_id.clone(),
                epoch: epoch.clone(),
                prompt: prompt.clone(),
                admission_id: admission_id.clone(),
                reason,
            }),
            _ => None,
        };
        if let Some(uncertain) = next {
            self.submit = uncertain;
        }
    }

    /// Handles a transport disconnect for `run`. Retains session, cursor and transcript for
    /// same-epoch recovery and marks any in-flight submission as uncertain.
    pub fn on_disconnected(&mut self, run: u64, reason: String) {
        if run == 0 || run != self.active_run {
            return;
        }
        self.lifecycle = SessionLifecycle::Disconnected;
        self.last_error = Some(reason.clone());
        self.mark_stale_run_submission_uncertain(0, reason);
    }

    pub(crate) fn owns_open(&self, run: u64, epoch: &str, request_id: &str) -> bool {
        matches!(
            &self.lifecycle,
            SessionLifecycle::CreatingSession {
                run: r, epoch: e, request_id: rid,
            } if *r == run && e == epoch && rid == request_id
        )
    }

    /// Accepts an opened session only for the request that still owns it.
    pub fn on_session_created(
        &mut self,
        run: u64,
        epoch: &str,
        request_id: &str,
        result: Result<String, String>,
    ) -> bool {
        if !self.owns_open(run, epoch, request_id) {
            return false;
        }
        match result {
            Ok(session_id) => {
                self.known_session = Some((session_id.clone(), epoch.to_owned()));
                self.pending_create = None;
                self.last_seq = 0;
                self.replay_target_seq = 0;
                self.replay_zero_progress_retried = false;
                self.lifecycle = SessionLifecycle::Ready {
                    run,
                    session_id,
                    epoch: epoch.to_owned(),
                };
                self.last_error = None;
            }
            Err(reason) => {
                self.lifecycle = SessionLifecycle::Disconnected;
                self.last_error = Some(reason);
            }
        }
        true
    }

    /// Applies the result of `session.events.since` only if `(run, session_id, epoch, request_id)`
    /// still owns it. May return a fresh `CreateSession` effect if the gateway reported a new epoch.
    pub fn on_replay_result(
        &mut self,
        run: u64,
        session_id: &str,
        epoch: &str,
        request_id: &str,
        result: Result<ReplayBatch, String>,
    ) -> Option<ChatEffect> {
        let owns = matches!(
            &self.lifecycle,
            SessionLifecycle::Replaying {
                run: r,
                session_id: sid,
                epoch: e,
                request_id: rid,
            } if *r == run && sid == session_id && e == epoch && rid == request_id
        );
        if !owns {
            return None;
        }
        match result {
            Err(reason) => {
                self.lifecycle = SessionLifecycle::Disconnected;
                self.last_error = Some(reason);
                None
            }
            Ok(mut batch) => {
                if let Some(batch_epoch) = batch.epoch.as_deref().filter(|e| !e.is_empty()) {
                    if batch_epoch != epoch {
                        let new_epoch = batch_epoch.to_owned();
                        self.invalidate_for_new_epoch();
                        let new_req = self.alloc_id("crt");
                        self.pending_create = Some((new_epoch.clone(), new_req.clone()));
                        self.lifecycle = SessionLifecycle::CreatingSession {
                            run,
                            epoch: new_epoch.clone(),
                            request_id: new_req.clone(),
                        };
                        return Some(ChatEffect::CreateSession {
                            run,
                            epoch: new_epoch,
                            request_id: new_req,
                        });
                    }
                }

                let prev_last_seq = self.last_seq;
                self.replay_target_seq = self.replay_target_seq.max(batch.latest_seq);
                batch.events.sort_by_key(|ev| ev.seq.unwrap_or(u64::MAX));
                if batch.truncated {
                    let id = self.alloc_id("sys");
                    self.push_message(ChatMessage {
                        id,
                        role: Role::System,
                        content: "Some earlier events were missed during reconnect.".to_owned(),
                        status: MessageStatus::Complete,
                    });
                    if let Some(first_seq) = batch.events.iter().filter_map(|e| e.seq).min() {
                        if first_seq > self.last_seq + 1 {
                            self.last_seq = first_seq - 1;
                        }
                    } else if batch.latest_seq > self.last_seq {
                        self.last_seq = batch.latest_seq;
                    }
                }

                for mut ev in batch.events {
                    if let Some(seq) = ev.seq {
                        if seq > self.last_seq + 1 {
                            self.lifecycle = SessionLifecycle::Disconnected;
                            self.last_error = Some(format!(
                                "Replay gap: expected event {}, got {seq}.",
                                self.last_seq + 1
                            ));
                            return None;
                        }
                    }
                    ev.run = run;
                    if ev.session_id.is_none() {
                        ev.session_id = Some(session_id.to_owned());
                    }
                    self.apply_contiguous_event(ev);
                }

                if self.last_seq < self.replay_target_seq {
                    if self.last_seq > prev_last_seq || !self.replay_zero_progress_retried {
                        self.replay_zero_progress_retried = self.last_seq == prev_last_seq;
                        let next_req = self.alloc_id("rpl");
                        self.lifecycle = SessionLifecycle::Replaying {
                            run,
                            session_id: session_id.to_owned(),
                            epoch: epoch.to_owned(),
                            request_id: next_req.clone(),
                        };
                        return Some(ChatEffect::ReplayEvents {
                            run,
                            session_id: session_id.to_owned(),
                            epoch: epoch.to_owned(),
                            last_seen: self.last_seq,
                            request_id: next_req,
                        });
                    }
                    self.lifecycle = SessionLifecycle::Disconnected;
                    self.last_error = Some(format!(
                        "Replay stalled at event {}, expected {}.",
                        self.last_seq, self.replay_target_seq
                    ));
                    self.replay_target_seq = 0;
                    self.replay_zero_progress_retried = false;
                    return None;
                }

                self.replay_target_seq = 0;
                self.replay_zero_progress_retried = false;
                self.lifecycle = SessionLifecycle::Ready {
                    run,
                    session_id: session_id.to_owned(),
                    epoch: epoch.to_owned(),
                };
                self.last_error = None;
                None
            }
        }
    }
}
