//! Event application, streaming and submission transitions for [`ChatState`].

use super::types::{
    ChatEffect, ChatMessage, GatewayEvent, GatewayEventKind, MessageStatus, Role, SessionLifecycle,
    SubmitError, SubmitReceipt, SubmitRejected, SubmitState, MAX_COMPLETED_ADMISSIONS,
};
use super::ChatState;

impl ChatState {
    /// Initiates a prompt submission, enforcing Invariant D independently of UI state.
    pub fn submit(&mut self) -> Result<ChatEffect, SubmitRejected> {
        let (run, session_id, epoch) = match &self.lifecycle {
            SessionLifecycle::Ready {
                run,
                session_id,
                epoch,
            } => (*run, session_id.clone(), epoch.clone()),
            _ => return Err(SubmitRejected::NotReady),
        };
        match &self.submit {
            SubmitState::Idle | SubmitState::Failed { .. } => {}
            SubmitState::Submitting { .. } | SubmitState::Streaming { .. } => {
                return Err(SubmitRejected::InFlight);
            }
            SubmitState::Uncertain { .. } => return Err(SubmitRejected::UncertainOutcome),
        }
        let prompt = self.composer.clone();
        if prompt.trim().is_empty() {
            return Err(SubmitRejected::Empty);
        }
        let op_id = self.alloc_id("sub");
        for aid in self.seen_admissions.clone() {
            push_bounded(&mut self.prior_admissions, aid);
        }
        if let Some(active) = self.active_assistant_id.clone() {
            push_bounded(&mut self.prior_admissions, active);
        }
        self.last_error = None;
        self.submit = SubmitState::Submitting {
            op_id: op_id.clone(),
            run,
            session_id: session_id.clone(),
            epoch: epoch.clone(),
            prompt: prompt.clone(),
        };
        Ok(ChatEffect::SubmitPrompt {
            run,
            session_id,
            epoch,
            op_id,
            text: prompt,
        })
    }

    /// Explicitly resolves an uncertain submission back to `Idle` whilst keeping the composer draft.
    pub fn resolve_uncertainty(&mut self) {
        if let SubmitState::Uncertain { admission_id, .. } = &self.submit {
            if let Some(aid) = admission_id.clone() {
                push_bounded(&mut self.dismissed_admissions, aid.clone());
                push_bounded(&mut self.seen_admissions, aid);
            }
            self.submit = SubmitState::Idle;
        }
    }

    /// Applies the result of `prompt.submit` only if `(run, session_id, epoch, op_id)` still owns it.
    pub fn on_submit_result(
        &mut self,
        run: u64,
        session_id: &str,
        epoch: &str,
        op_id: &str,
        result: Result<SubmitReceipt, SubmitError>,
    ) -> bool {
        if run == 0 || run != self.active_run {
            return false;
        }
        if !matches!(&self.known_session, Some((sid, ep)) if sid == session_id && ep == epoch) {
            return false;
        }
        let (prompt, existing_admission) = match &self.submit {
            SubmitState::Submitting {
                op_id: cur,
                session_id: sid,
                epoch: ep,
                prompt,
                ..
            } if cur == op_id && sid == session_id && ep == epoch => (prompt.clone(), None),
            SubmitState::Streaming {
                op_id: cur,
                session_id: sid,
                epoch: ep,
                prompt,
                admission_id,
                ..
            }
            | SubmitState::Uncertain {
                op_id: cur,
                session_id: sid,
                epoch: ep,
                prompt,
                admission_id,
                ..
            } if cur == op_id && sid == session_id && ep == epoch => {
                (prompt.clone(), admission_id.clone())
            }
            _ => return false,
        };

        match result {
            Ok(receipt) => {
                let bound_admission = receipt.admission_id.or(existing_admission);
                if let Some(aid) = bound_admission.as_ref() {
                    push_bounded(&mut self.seen_admissions, aid.clone());
                }
                self.confirm_submitted_prompt(op_id, &prompt);
                if receipt.terminal {
                    if receipt.failed {
                        let reason = receipt
                            .error
                            .unwrap_or_else(|| "The turn failed.".to_owned());
                        self.last_error = Some(reason.clone());
                        self.submit = SubmitState::Failed { reason };
                    } else {
                        self.submit = SubmitState::Idle;
                    }
                } else {
                    self.submit = SubmitState::Streaming {
                        op_id: op_id.to_owned(),
                        run,
                        session_id: session_id.to_owned(),
                        epoch: epoch.to_owned(),
                        prompt,
                        admission_id: bound_admission,
                    };
                }
            }
            Err(SubmitError::Timeout(reason) | SubmitError::Transport(reason)) => {
                self.last_error = Some(reason.clone());
                self.submit = SubmitState::Uncertain {
                    op_id: op_id.to_owned(),
                    session_id: session_id.to_owned(),
                    epoch: epoch.to_owned(),
                    prompt,
                    admission_id: existing_admission,
                    reason,
                };
            }
            Err(SubmitError::Rejected(reason)) => {
                self.last_error = Some(reason.clone());
                self.submit = SubmitState::Failed { reason };
            }
        }
        true
    }

    /// Processes a live gateway event, enforcing run/session/epoch ownership, deduplication
    /// and gap detection (requesting replay from `last_seq` on any gap).
    pub fn on_event(&mut self, event: GatewayEvent) -> Option<ChatEffect> {
        self.apply_contiguous_event(event)
    }

    pub(super) fn apply_contiguous_event(&mut self, event: GatewayEvent) -> Option<ChatEffect> {
        if event.run == 0 || event.run != self.active_run {
            return None;
        }
        let (active_session, active_epoch) = self.known_session.as_ref()?;
        if event.session_id.as_deref() != Some(active_session.as_str()) {
            return None;
        }
        if let Some(ev_epoch) = event.replay_epoch.as_deref().filter(|e| !e.is_empty()) {
            if ev_epoch != active_epoch {
                return None;
            }
        }

        if let Some(seq) = event.seq {
            if seq <= self.last_seq {
                return None;
            }
            if seq > self.last_seq + 1 {
                self.replay_target_seq = self.replay_target_seq.max(seq);
                if matches!(self.lifecycle, SessionLifecycle::Replaying { .. }) {
                    return None;
                }
                let session_id = active_session.clone();
                let epoch = active_epoch.clone();
                let run = self.active_run;
                let request_id = self.alloc_id("rpl");
                self.lifecycle = SessionLifecycle::Replaying {
                    run,
                    session_id: session_id.clone(),
                    epoch: epoch.clone(),
                    request_id: request_id.clone(),
                };
                return Some(ChatEffect::ReplayEvents {
                    run,
                    session_id,
                    epoch,
                    last_seen: self.last_seq,
                    request_id,
                });
            }
        }

        self.apply_event_kind(event.kind, event.seq);
        if let Some(seq) = event.seq {
            self.last_seq = seq;
        }
        None
    }

    fn apply_event_kind(&mut self, kind: GatewayEventKind, seq: Option<u64>) {
        let (admission, turn) = match &kind {
            GatewayEventKind::MessageStart {
                admission_id,
                turn_id,
            }
            | GatewayEventKind::MessageDelta {
                admission_id,
                turn_id,
                ..
            }
            | GatewayEventKind::MessageComplete {
                admission_id,
                turn_id,
                ..
            } => (admission_id.as_deref(), turn_id.as_deref()),
            GatewayEventKind::Other => return,
        };
        // Replay can give a late frame a new sequence number. Still advance
        // the cursor, but never let it reopen a visible or recently closed row.
        if admission.or(turn).is_some_and(|id| self.reply_finished(id)) {
            return;
        }
        self.promote_pending_submission(admission);
        if let Some(id) = admission {
            push_bounded(&mut self.seen_admissions, id.to_owned());
        }
        match kind {
            GatewayEventKind::MessageStart {
                turn_id,
                admission_id,
            } => {
                let msg_id = admission_id
                    .or(turn_id)
                    .unwrap_or_else(|| format!("assistant-{}", seq.unwrap_or(0)));
                self.ensure_assistant_message(&msg_id);
                self.active_assistant_id = Some(msg_id);
            }
            GatewayEventKind::MessageDelta {
                turn_id,
                admission_id,
                text,
            } => {
                let msg_id = admission_id
                    .or(turn_id)
                    .or_else(|| self.active_assistant_id.clone())
                    .unwrap_or_else(|| format!("assistant-{}", seq.unwrap_or(0)));
                self.append_assistant(msg_id, &text, false);
            }
            GatewayEventKind::MessageComplete {
                turn_id,
                admission_id,
                text,
                status,
                error,
            } => {
                let dismissed = admission_id
                    .as_deref()
                    .is_some_and(|aid| self.dismissed_admissions.iter().any(|c| c == aid));
                let settles_active =
                    !dismissed && self.completion_owns_active(admission_id.as_deref());
                let msg_id = admission_id
                    .or(turn_id)
                    .or_else(|| self.active_assistant_id.clone())
                    .unwrap_or_else(|| format!("assistant-{}", seq.unwrap_or(0)));
                push_bounded(&mut self.completed_admissions, msg_id.clone());
                if self.active_assistant_id.as_deref() == Some(msg_id.as_str()) {
                    self.active_assistant_id = None;
                }
                if status == "complete" {
                    self.complete_reply(&msg_id, &text, error.as_deref(), settles_active);
                } else {
                    let reason = error.unwrap_or_else(|| format!("Turn ended with {status}."));
                    let show_failure =
                        settles_active || (!dismissed && matches!(self.submit, SubmitState::Idle));
                    self.fail_reply(&msg_id, &text, reason, show_failure);
                }
            }
            GatewayEventKind::Other => {}
        }
    }

    fn complete_reply(&mut self, id: &str, text: &str, error: Option<&str>, settles_active: bool) {
        let limit = self.max_message_bytes;
        let message = self.ensure_assistant_message(id);
        if !text.is_empty() {
            message.content = bound_text(text, limit);
        }
        message.status = MessageStatus::Complete;
        if settles_active {
            self.submit = SubmitState::Idle;
            self.last_error = None;
            if error == Some("reply_not_saved") {
                self.warn_unsaved_reply(!text.is_empty());
            }
        }
    }

    fn fail_reply(&mut self, id: &str, text: &str, reason: String, show_failure: bool) {
        let limit = self.max_message_bytes;
        let message = if text.is_empty() {
            self.transcript
                .iter_mut()
                .find(|m| m.role == Role::Assistant && m.id == id)
        } else {
            let message = self.ensure_assistant_message(id);
            message.content = bound_text(text, limit);
            Some(message)
        };
        if let Some(message) = message {
            message.status = MessageStatus::Failed;
        }
        let err_id = self.alloc_id("err");
        self.push_message(ChatMessage {
            id: err_id,
            role: Role::Error,
            content: reason.clone(),
            status: MessageStatus::Failed,
        });
        if show_failure {
            self.last_error = Some(reason.clone());
            self.submit = SubmitState::Failed { reason };
        }
    }

    fn reply_finished(&self, id: &str) -> bool {
        self.completed_admissions.iter().any(|done| done == id)
            || self.transcript.iter().rev().any(|row| {
                row.role == Role::Assistant
                    && row.id == id
                    && row.status != MessageStatus::Streaming
            })
    }

    fn is_non_promotable(&self, aid: &str) -> bool {
        self.completed_admissions.iter().any(|c| c == aid)
            || self.dismissed_admissions.iter().any(|c| c == aid)
            || self.prior_admissions.iter().any(|c| c == aid)
    }

    fn admission_matches(&self, bound: Option<&str>, event_id: Option<&str>) -> bool {
        match bound {
            Some(id) => event_id == Some(id),
            None => event_id.is_none_or(|id| !self.is_non_promotable(id)),
        }
    }

    fn completion_owns_active(&self, event_id: Option<&str>) -> bool {
        matches!(&self.submit, SubmitState::Streaming { admission_id, .. }
            if self.admission_matches(admission_id.as_deref(), event_id))
    }

    fn promote_pending_submission(&mut self, event_id: Option<&str>) -> bool {
        let (op_id, session_id, epoch, prompt, bound) = match &self.submit {
            SubmitState::Submitting {
                op_id,
                session_id,
                epoch,
                prompt,
                ..
            } => (op_id, session_id, epoch, prompt, None),
            SubmitState::Uncertain {
                op_id,
                session_id,
                epoch,
                prompt,
                admission_id,
                ..
            } => {
                // A missing recovery record cannot be resolved by an unrelated event.
                if admission_id.is_none() && prompt.is_empty() {
                    return false;
                }
                (op_id, session_id, epoch, prompt, admission_id.as_deref())
            }
            _ => return false,
        };
        if !self.admission_matches(bound, event_id) {
            return false;
        }
        let op_id = op_id.clone();
        let session_id = session_id.clone();
        let epoch = epoch.clone();
        let prompt = prompt.clone();
        let admission_id = bound.or(event_id).map(str::to_owned);
        self.confirm_submitted_prompt(&op_id, &prompt);
        self.submit = SubmitState::Streaming {
            op_id,
            run: self.active_run,
            session_id,
            epoch,
            prompt,
            admission_id,
        };
        true
    }

    fn confirm_submitted_prompt(&mut self, op_id: &str, prompt: &str) {
        if self.confirmed_ops.iter().any(|id| id == op_id) {
            return;
        }
        push_bounded(&mut self.confirmed_ops, op_id.to_owned());
        let user_id = format!("user-{op_id}");
        if !self.transcript.iter().any(|m| m.id == user_id) {
            self.push_message(ChatMessage {
                id: user_id,
                role: Role::User,
                content: prompt.to_owned(),
                status: MessageStatus::Complete,
            });
        }
        if self.composer == prompt {
            self.composer.clear();
        }
        self.confirmed_seq += 1;
        self.confirmed_prompt = Some(prompt.to_owned());
    }

    fn ensure_assistant_message(&mut self, id: &str) -> &mut ChatMessage {
        if let Some(pos) = self
            .transcript
            .iter()
            .position(|m| m.role == Role::Assistant && m.id == id)
        {
            return &mut self.transcript[pos];
        }
        self.push_message(ChatMessage {
            id: id.to_owned(),
            role: Role::Assistant,
            content: String::new(),
            status: MessageStatus::Streaming,
        });
        self.transcript.back_mut().expect("message was just pushed")
    }

    pub(crate) fn warn_unsaved_reply(&mut self, visible: bool) {
        self.last_error = Some(if visible {
            "The turn finished but the reply was not saved. Copy it before closing this window."
        } else {
            "The turn finished but its reply could not be recovered. A tool may already have run."
        }.into());
    }

    pub(crate) fn restore_message(&mut self, role: Role, content: String) {
        let id = self.alloc_id("saved");
        self.push_message(ChatMessage {
            id,
            role,
            content: bound_text(&content, self.max_message_bytes),
            status: MessageStatus::Complete,
        });
    }

    pub(crate) fn resume_running_turn(
        &mut self,
        admission: &str,
        prefix: Option<&str>,
        clipped: bool,
    ) {
        self.promote_pending_submission(Some(admission));
        if let Some(text) = prefix.filter(|text| !text.is_empty()) {
            self.append_assistant(admission.to_owned(), text, clipped);
        }
    }

    fn append_assistant(&mut self, id: String, text: &str, clipped: bool) {
        // Once a character does not fit, later text cannot fill the spare
        // bytes without making a gap in the displayed prefix.
        if self.clipped_assistant_id.as_deref() != Some(&id) {
            let limit = self.max_message_bytes;
            let content = &mut self.ensure_assistant_message(&id).content;
            let end = text.floor_char_boundary(limit.saturating_sub(content.len()));
            content.push_str(&text[..end]);
            if clipped || end < text.len() {
                self.clipped_assistant_id = Some(id.clone());
            }
        }
        self.active_assistant_id = Some(id);
    }

    pub(crate) fn restore_interruption(
        &mut self,
        op_id: String,
        admission_id: Option<String>,
        prompt: String,
        reason: &str,
    ) {
        let Some((session_id, epoch)) = self.known_session.clone() else {
            return;
        };
        if !prompt.is_empty() {
            // Do not treat a restored prompt as a new composer confirmation.
            push_bounded(&mut self.confirmed_ops, op_id.clone());
            self.restore_message(Role::User, prompt.clone());
        }
        self.submit = SubmitState::Uncertain {
            op_id,
            session_id,
            epoch,
            prompt,
            admission_id,
            reason: reason.to_owned(),
        };
    }

    pub(super) fn push_message(&mut self, message: ChatMessage) {
        while self.transcript.len() >= self.max_messages {
            self.transcript.pop_front();
        }
        self.transcript.push_back(message);
    }
}

fn push_bounded(queue: &mut std::collections::VecDeque<String>, value: String) {
    if queue.iter().any(|existing| existing == &value) {
        return;
    }
    while queue.len() >= MAX_COMPLETED_ADMISSIONS {
        queue.pop_front();
    }
    queue.push_back(value);
}

fn bound_text(text: &str, max_bytes: usize) -> String {
    let end = text.floor_char_boundary(max_bytes.min(text.len()));
    text[..end].to_owned()
}
