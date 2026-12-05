//! `setup.status`: whether a first prompt can run, for the screen a person sees before their
//! first chat. The answer is `{ready, reason, provider_configured}`: `reason` is one of
//! `ready`, `no_model` (none configured), `no_key` (the provider needs a key and has none) or
//! `key_removed` (a key start-up had was taken out), and `provider_configured` is upstream's
//! name for the same fact as `ready`.
//!
//! It reads the state a turn would, the model and key the gateway holds (so a key saved
//! through `model.save_key` counts at once), and answers with a reason word and 2 booleans:
//! never a key, a name, an address or any value from the config. `setup.runtime_check` says
//! more, and is the screen's later check.
//!
//! Differences from upstream at `ae2a81cc`: it checks the one profile this gateway serves, not
//! each profile, and has no free-tier record.

use serde_json::{json, Value};

use super::{ready, Chat, Handler, Unready};

pub(super) const METHODS: &[(&str, Handler)] = &[("setup.status", |r| ready(Ok(status(&r.chat))))];

fn status(chat: &Chat) -> Value {
    let reason = match chat.readiness() {
        Ok(_) => "ready",
        Err(Unready::NoModel) => "no_model",
        Err(Unready::NoKey(_)) => "no_key",
        Err(Unready::KeyRemoved(_)) => "key_removed",
    };
    let ready = reason == "ready";
    json!({"ready": ready, "reason": reason, "provider_configured": ready})
}
