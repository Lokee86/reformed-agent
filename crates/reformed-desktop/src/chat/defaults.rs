//! Session model and reasoning-effort defaults transitions for [`ChatState`].

use crate::session_controls::{SessionDefaultsPatch, SessionDefaultsReply, SessionDefaultsState};

use super::{ChatEffect, ChatState, SessionLifecycle};

impl ChatState {
    pub fn defaults(&self) -> &SessionDefaultsState {
        &self.defaults
    }

    /// Requests a mid-reply or idle session-defaults update. Stays enabled whilst a turn is
    /// streaming so model and reasoning effort can be queued for subsequent admissions.
    pub fn request_defaults_update(&mut self, patch: SessionDefaultsPatch) -> Option<ChatEffect> {
        if !self.defaults.loaded || self.defaults.updating {
            return None;
        }
        let SessionLifecycle::Ready {
            run, session_id, ..
        } = &self.lifecycle
        else {
            return None;
        };
        let run = *run;
        let session_id = session_id.clone();
        self.defaults.updating = true;
        self.defaults.last_error = None;
        Some(ChatEffect::UpdateSessionDefaults {
            run,
            session_id,
            expected_revision: self.defaults.settings_revision,
            patch,
        })
    }

    pub fn on_session_defaults_loaded(
        &mut self,
        run: u64,
        session_id: &str,
        res: Result<SessionDefaultsReply, String>,
    ) {
        if run == 0 || run != self.active_run || self.session_id() != Some(session_id) {
            return;
        }
        match res {
            Ok(reply) => {
                // Never let a stale initial load overwrite a newer confirmed update.
                if self.defaults.loaded && reply.settings_revision < self.defaults.settings_revision
                {
                    return;
                }
                self.defaults.loaded = true;
                self.defaults.model = reply.model;
                self.defaults.reasoning_effort = reply.reasoning_effort;
                self.defaults.settings_revision = reply.settings_revision;
                if let Some(efforts) = reply.supported_efforts {
                    self.defaults.available_efforts = efforts;
                }
                self.defaults.last_error = None;
            }
            Err(err) => {
                self.defaults.last_error = Some(err);
            }
        }
    }

    pub fn on_model_options_loaded(&mut self, run: u64, models: Vec<String>) {
        if run == 0 || run != self.active_run {
            return;
        }
        self.defaults.available_models = models;
    }

    pub fn on_session_defaults_updated(
        &mut self,
        run: u64,
        session_id: &str,
        res: Result<SessionDefaultsReply, String>,
    ) {
        if run == 0 || run != self.active_run || self.session_id() != Some(session_id) {
            return;
        }
        self.defaults.updating = false;
        match res {
            Ok(reply) => {
                self.defaults.loaded = true;
                self.defaults.model = reply.model;
                self.defaults.reasoning_effort = reply.reasoning_effort;
                self.defaults.settings_revision = reply.settings_revision;
                if let Some(efforts) = reply.supported_efforts {
                    self.defaults.available_efforts = efforts;
                }
                self.defaults.last_error = None;
            }
            Err(err) => {
                self.defaults.last_error = Some(err);
            }
        }
    }
}
