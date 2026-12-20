//! C2C-2 explicit file-backed state mode and compaction policy configuration.

use serde::{Deserialize, Serialize};

/// Session state lifecycle mode (`context_policy.state_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateMode {
    /// Existing compatible session behaviour.
    #[default]
    Standard,
    /// Explicit file-backed `<profile>/sessions/<session_id>/STATE.md` mode;
    /// never invokes a hidden auxiliary summariser.
    FileBacked,
}

/// Policy governing automatic context reduction (`context_policy.compaction_policy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPolicy {
    /// Existing compatible automatic compaction behaviour.
    Allow,
    /// Automatic reduction permitted only with durable, verifiable disclosure.
    Disclose,
    /// Automatic reduction refused; explicit curation with archival required.
    Forbid,
}

/// Context state and compaction policy configuration (`[context_policy]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ContextPolicyConfig {
    #[serde(default)]
    pub state_mode: StateMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_policy: Option<CompactionPolicy>,
}

impl ContextPolicyConfig {
    pub fn is_default(&self) -> bool {
        self.state_mode == StateMode::Standard && self.compaction_policy.is_none()
    }

    /// Resolves the effective compaction policy: `Allow` in `Standard` mode and
    /// `Forbid` in `FileBacked` mode unless explicitly overridden.
    pub fn effective_compaction_policy(&self) -> CompactionPolicy {
        self.compaction_policy.unwrap_or(match self.state_mode {
            StateMode::Standard => CompactionPolicy::Allow,
            StateMode::FileBacked => CompactionPolicy::Forbid,
        })
    }

    /// Returns `true` only when automatic context reduction is permitted.
    pub fn allows_automatic_compaction(&self) -> bool {
        self.effective_compaction_policy() != CompactionPolicy::Forbid
    }

    /// Hidden auxiliary LLM summarisers are forbidden in `FileBacked` mode under every policy.
    pub fn allows_hidden_summariser(&self) -> bool {
        self.state_mode != StateMode::FileBacked
    }
}
