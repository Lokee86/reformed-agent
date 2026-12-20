//! Durable per-session model and reasoning-effort defaults (`session.defaults.get`,
//! `session.defaults.update`) and immutable per-turn model/effort snapshots.
//!
//! Updates are validated atomically before persisting to `desktop_session_defaults` in a single
//! SQLite transaction. In-memory session defaults update only after commit, and in-flight or
//! already-admitted turns keep the [`TurnModelConfig`] captured at admission time.

use hermes_core::model_capabilities::validate_reasoning_effort;
use hermes_provider_runtime::resolve_provider_and_model;
use serde_json::{json, Map, Value};

use super::{
    blocking, ready, Chat, Handler, RpcError, INVALID_PARAMS, SESSION_NOT_FOUND,
    STORAGE_UNAVAILABLE,
};

/// Optimistic concurrency conflict when `expected_revision` does not match the persisted revision.
pub(crate) const REVISION_CONFLICT: i64 = 4090;
/// Model or reasoning-effort validation failure (rejected atomically before commit).
pub(crate) const INVALID_MODEL_CONFIG: i64 = 4002;

/// Immutable model and reasoning-effort tuple captured at prompt admission and used throughout
/// the turn (including across gateway restarts for recovered queued prompts).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TurnModelConfig {
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) settings_revision: u64,
}

/// Durable per-session defaults applied to subsequent prompt admissions (`applies_from:
/// "next_admission"`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionDefaults {
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) settings_revision: u64,
}

impl SessionDefaults {
    pub(crate) fn snapshot(&self) -> TurnModelConfig {
        TurnModelConfig {
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            settings_revision: self.settings_revision,
        }
    }
}

/// Partial-update patch for a single optional string field: omitted leaves unchanged, `null`
/// clears the override, and a string sets a new value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FieldPatch {
    Keep,
    Clear,
    Set(String),
}

impl FieldPatch {
    pub(crate) fn apply(&self, current: Option<&str>) -> Option<String> {
        match self {
            Self::Keep => current.map(str::to_owned),
            Self::Clear => None,
            Self::Set(value) => Some(value.clone()),
        }
    }
}

/// Failure modes returned by the durable session-defaults SQLite transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DefaultsStoreError {
    RevisionConflict { current_revision: u64 },
    Storage(String),
}

pub(super) const METHODS: &[(&str, Handler)] = &[
    ("session.defaults.get", |r| {
        ready(r.chat.session_defaults_get(&r.params))
    }),
    ("session.defaults.update", |r| {
        ready(r.chat.session_defaults_update(&r.params))
    }),
];

fn parse_session_id(params: &Map<String, Value>) -> Result<&str, RpcError> {
    let Some(sid) = params.get("session_id").and_then(Value::as_str) else {
        return Err((INVALID_PARAMS, "session_id must be a string".into()));
    };
    if sid.is_empty() || sid != sid.trim() {
        return Err((
            INVALID_PARAMS,
            "session_id must be non-empty and canonical".into(),
        ));
    }
    Ok(sid)
}

fn parse_expected_revision(params: &Map<String, Value>) -> Result<Option<u64>, RpcError> {
    match params.get("expected_revision") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(num)) => num.as_u64().map(Some).ok_or_else(|| {
            (
                INVALID_PARAMS,
                "expected_revision must be a non-negative integer".into(),
            )
        }),
        Some(_) => Err((
            INVALID_PARAMS,
            "expected_revision must be a non-negative integer".into(),
        )),
    }
}

fn parse_string_patch(params: &Map<String, Value>, key: &str) -> Result<FieldPatch, RpcError> {
    match params.get(key) {
        None => Ok(FieldPatch::Keep),
        Some(Value::Null) => Ok(FieldPatch::Clear),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err((
                    INVALID_PARAMS,
                    format!("{key} must be a non-empty string or null"),
                ));
            }
            Ok(FieldPatch::Set(trimmed.to_owned()))
        }
        Some(_) => Err((INVALID_PARAMS, format!("{key} must be a string or null"))),
    }
}

fn canonicalize_model_patch(patch: FieldPatch) -> Result<FieldPatch, RpcError> {
    match patch {
        FieldPatch::Keep => Ok(FieldPatch::Keep),
        FieldPatch::Clear => Ok(FieldPatch::Clear),
        FieldPatch::Set(raw) => {
            let (model, provider) = super::model::parse_switch(&raw).ok_or_else(|| {
                (
                    INVALID_MODEL_CONFIG,
                    format!("unsupported model switch: {raw}"),
                )
            })?;
            let canonical = match provider {
                Some(provider) => format!("{provider}:{model}"),
                None => model,
            };
            Ok(FieldPatch::Set(canonical))
        }
    }
}

impl Chat {
    /// Resolves the canonical `provider:model` display string for `session_model` (or the
    /// gateway default when `None`).
    fn effective_model_string(&self, session_model: Option<&str>) -> Option<String> {
        let raw = session_model.or_else(|| self.model())?;
        let (provider, model_id) = resolve_provider_and_model(&self.config, raw);
        Some(format!("{provider}:{model_id}"))
    }

    fn validate_candidate(
        &self,
        candidate_model: Option<&str>,
        candidate_effort: Option<&str>,
    ) -> Result<Option<String>, RpcError> {
        let effective_raw = candidate_model.or_else(|| self.model());
        let Some(effort) = candidate_effort else {
            return Ok(self.effective_model_string(candidate_model));
        };
        let Some(raw_model) = effective_raw else {
            return Err((
                INVALID_MODEL_CONFIG,
                "reasoning_effort requires a configured or selected model".into(),
            ));
        };
        let (provider, model_id) = resolve_provider_and_model(&self.config, raw_model);
        let validation = validate_reasoning_effort(&model_id, &provider, effort, true)
            .map_err(|err| (INVALID_MODEL_CONFIG, err.to_string()))?;
        Ok(Some(format!(
            "{}:{}",
            provider.trim(),
            validation.entry.canonical_id
        )))
    }

    /// Lists reasoning-effort levels supported by the effective model, matching the exact
    /// capability validator used during `session.defaults.update`.
    fn supported_efforts_for(&self, session_model: Option<&str>) -> Vec<String> {
        let Some(raw) = session_model.or_else(|| self.model()) else {
            return Vec::new();
        };
        let (provider, model_id) = resolve_provider_and_model(&self.config, raw);
        ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .filter(|e| validate_reasoning_effort(&model_id, &provider, e, true).is_ok())
            .map(str::to_owned)
            .collect()
    }

    fn session_defaults_get(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = parse_session_id(params)?;
        let Some(session) = self.lock_sessions().get(session_id).cloned() else {
            return Err((SESSION_NOT_FOUND, "session not found".into()));
        };
        let defaults = session.defaults();
        let effective_model = self.effective_model_string(defaults.model.as_deref());
        let supported_efforts = self.supported_efforts_for(defaults.model.as_deref());
        Ok(json!({
            "session_id": session_id,
            "settings_revision": defaults.settings_revision,
            "effective": {
                "model": effective_model,
                "reasoning_effort": defaults.reasoning_effort,
            },
            "override": {
                "model": defaults.model,
                "reasoning_effort": defaults.reasoning_effort,
            },
            "supported_efforts": supported_efforts,
            "applies_from": "next_admission",
        }))
    }

    fn session_defaults_update(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = parse_session_id(params)?;
        let expected_revision = parse_expected_revision(params)?;
        let model_patch = canonicalize_model_patch(parse_string_patch(params, "model")?)?;
        let effort_patch = parse_string_patch(params, "reasoning_effort")?;

        let Some(session) = self.lock_sessions().get(session_id).cloned() else {
            return Err((SESSION_NOT_FOUND, "session not found".into()));
        };
        let Some(store) = self.admissions.get() else {
            return Err((
                STORAGE_UNAVAILABLE,
                "storage_unavailable: session defaults store is not active".into(),
            ));
        };

        let result: Result<(SessionDefaults, Option<String>), RpcError> = blocking(|| {
            session.update_defaults(|current| {
                let candidate_model = model_patch.apply(current.model.as_deref());
                let candidate_effort = effort_patch.apply(current.reasoning_effort.as_deref());
                let effective_model = self.validate_candidate(
                    candidate_model.as_deref(),
                    candidate_effort.as_deref(),
                )?;
                let persisted_model_patch = match (&model_patch, &effective_model) {
                    (FieldPatch::Set(_), Some(canonical)) => FieldPatch::Set(canonical.clone()),
                    // Reconcile any legacy `config.set model` in-memory selection into SQLite so
                    // an effort-only update never clobbers an active in-memory model override.
                    (FieldPatch::Keep, _) => match current.model.as_deref() {
                        Some(in_mem) => FieldPatch::Set(in_mem.to_owned()),
                        None => FieldPatch::Keep,
                    },
                    _ => model_patch.clone(),
                };
                let persisted_effort_patch = match &effort_patch {
                    // Reconcile a legacy `config.set model` effort clear into SQLite so a
                    // subsequent model-only update never resurrects a stale persisted effort.
                    FieldPatch::Keep if current.reasoning_effort.is_none() => FieldPatch::Clear,
                    _ => effort_patch.clone(),
                };
                let committed = store
                    .update_session_defaults(
                        session_id,
                        expected_revision,
                        &persisted_model_patch,
                        &persisted_effort_patch,
                    )
                    .map_err(|err| match err {
                        DefaultsStoreError::RevisionConflict { current_revision } => (
                            REVISION_CONFLICT,
                            format!(
                                "revision_conflict: expected revision {}, current revision {current_revision}",
                                expected_revision.unwrap_or(0)
                            ),
                        ),
                        DefaultsStoreError::Storage(msg) => {
                            tracing::warn!(
                                "desktop session defaults were not persisted: {msg}"
                            );
                            (
                                STORAGE_UNAVAILABLE,
                                "storage_unavailable: session defaults were not recorded".into(),
                            )
                        }
                    })?;
                Ok((committed, effective_model))
            })
        });

        let (committed, effective_model) = result?;
        let supported_efforts = self.supported_efforts_for(committed.model.as_deref());
        Ok(json!({
            "session_id": session_id,
            "settings_revision": committed.settings_revision,
            "effective": {
                "model": effective_model,
                "reasoning_effort": committed.reasoning_effort,
            },
            "supported_efforts": supported_efforts,
            "applies_from": "next_admission",
        }))
    }
}

#[cfg(test)]
#[path = "defaults_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "defaults_review_tests.rs"]
mod review_tests;
