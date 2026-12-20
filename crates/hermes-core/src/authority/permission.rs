//! Four-level operator permission modes and monotonic permission envelopes (`T3C-4`).
//!
//! Composes directly onto [`super::ExecutionAuthority`] so every frontend and
//! runtime layer evaluates one authoritative representation without creating a
//! parallel permission subsystem.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};

/// Four-level operator-facing permission mode, ordered from most restrictive
/// to most permissive.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Prompt for edits, commands, external mutations and Git hooks.
    #[default]
    Supervised,
    /// Allow confined workspace edits; prompt for commands, external mutations and hooks.
    AutoAcceptEdits,
    /// Allow confined workspace edits and structurally classified safe commands.
    Auto,
    /// Allow unclassified shell and external mutations subject to policy and guards.
    FullAccess,
}

impl PermissionMode {
    /// All modes in ascending permissiveness order.
    pub const ALL: [Self; 4] = [
        Self::Supervised,
        Self::AutoAcceptEdits,
        Self::Auto,
        Self::FullAccess,
    ];

    /// Canonical snake_case identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Supervised => "supervised",
            Self::AutoAcceptEdits => "auto_accept_edits",
            Self::Auto => "auto",
            Self::FullAccess => "full_access",
        }
    }

    /// Parses a canonical snake_case or kebab-case mode string.
    /// Unknown values return `None` rather than defaulting to a permissive mode.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "supervised" => Some(Self::Supervised),
            "auto_accept_edits" | "auto-accept-edits" => Some(Self::AutoAcceptEdits),
            "auto" => Some(Self::Auto),
            "full_access" | "full-access" => Some(Self::FullAccess),
            _ => None,
        }
    }

    /// Monotonically clamps this mode so it cannot exceed `ceiling`.
    pub fn clamp(self, ceiling: Self) -> Self {
        self.min(ceiling)
    }

    /// Returns `true` when `self` is no more permissive than `ceiling`.
    pub fn is_within(self, ceiling: Self) -> bool {
        self <= ceiling
    }

    /// Baseline authorization decision before policy denials or mandatory approvals.
    pub const fn baseline_decision(self, action: ActionClass) -> ExecutionDecision {
        match action {
            ActionClass::HardlineViolation => ExecutionDecision::Deny,
            ActionClass::Unknown => ExecutionDecision::RequireApproval,
            ActionClass::ReadOnly => ExecutionDecision::Allow,
            ActionClass::ConfinedWorkspaceEdit => match self {
                Self::Supervised => ExecutionDecision::RequireApproval,
                Self::AutoAcceptEdits | Self::Auto | Self::FullAccess => ExecutionDecision::Allow,
            },
            ActionClass::ClassifiedSafeCommand => match self {
                Self::Supervised | Self::AutoAcceptEdits => ExecutionDecision::RequireApproval,
                Self::Auto | Self::FullAccess => ExecutionDecision::Allow,
            },
            ActionClass::UnclassifiedShellCommand
            | ActionClass::ExternalMutation
            | ActionClass::GitHookExecution => match self {
                Self::FullAccess => ExecutionDecision::Allow,
                Self::Supervised | Self::AutoAcceptEdits | Self::Auto => {
                    ExecutionDecision::RequireApproval
                }
            },
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PermissionMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown permission mode: {}", s.trim()))
    }
}

/// Structural classification of a proposed agent action.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ActionClass {
    /// Permitted read-only inspection within policy boundaries.
    ReadOnly,
    /// File creation or edit confined to the active workspace.
    ConfinedWorkspaceEdit,
    /// Command whose safety is established structurally.
    ClassifiedSafeCommand,
    /// Shell command not structurally classified as safe.
    UnclassifiedShellCommand,
    /// Built-in mutation affecting external state (network, remote Git, APIs).
    ExternalMutation,
    /// Operation that may invoke local repository Git hooks.
    GitHookExecution,
    /// Hardline security violation (always denied regardless of mode).
    HardlineViolation,
    /// Unclassified or unknown action (never defaults to unconditional allow).
    #[default]
    Unknown,
}

impl ActionClass {
    /// All action classes in deterministic order.
    pub const ALL: [Self; 8] = [
        Self::ReadOnly,
        Self::ConfinedWorkspaceEdit,
        Self::ClassifiedSafeCommand,
        Self::UnclassifiedShellCommand,
        Self::ExternalMutation,
        Self::GitHookExecution,
        Self::HardlineViolation,
        Self::Unknown,
    ];
}

/// Canonical three-state authorization outcome, ordered by restrictiveness
/// (`Allow < RequireApproval < Deny`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionDecision {
    Allow,
    RequireApproval,
    Deny,
}

impl ExecutionDecision {
    /// Monotonically combines two decisions: `Deny` dominates `RequireApproval`,
    /// which dominates `Allow`.
    pub fn combine(self, other: Self) -> Self {
        self.max(other)
    }
}

/// Provenance tag identifying which layer contributed an authority constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthoritySource {
    MachinePolicy,
    Session,
    Grant,
    RuntimeConstraint,
}

/// Narrowing-only constraint applied onto a [`PermissionEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityConstraint {
    /// Upper ceiling on effective permission mode.
    pub max_mode: PermissionMode,
    /// Action classes that must be unconditionally denied.
    #[serde(default)]
    pub deny_actions: BTreeSet<ActionClass>,
    /// Action classes that require explicit operator approval.
    #[serde(default)]
    pub require_approval_for: BTreeSet<ActionClass>,
    /// When `true`, Git hook execution requires explicit approval even in `FullAccess`.
    #[serde(default)]
    pub require_git_hook_approval: bool,
    /// Forces a generation increment even if the constraint does not tighten fields.
    #[serde(default)]
    pub bump_generation: bool,
}

impl Default for AuthorityConstraint {
    fn default() -> Self {
        Self {
            max_mode: PermissionMode::FullAccess,
            deny_actions: BTreeSet::new(),
            require_approval_for: BTreeSet::new(),
            require_git_hook_approval: false,
            bump_generation: false,
        }
    }
}

/// Monotonic permission envelope carried inside [`super::ExecutionAuthority`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PermissionEnvelope {
    effective_mode: PermissionMode,
    #[serde(default)]
    denied_actions: BTreeSet<ActionClass>,
    #[serde(default)]
    mandatory_approvals: BTreeSet<ActionClass>,
    #[serde(default)]
    allow_git_hooks_without_prompt: bool,
    #[serde(default)]
    generation: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPermissionEnvelope {
    effective_mode: PermissionMode,
    #[serde(default)]
    denied_actions: BTreeSet<ActionClass>,
    #[serde(default)]
    mandatory_approvals: BTreeSet<ActionClass>,
    #[serde(default)]
    allow_git_hooks_without_prompt: bool,
    #[serde(default)]
    generation: u64,
}

impl<'de> Deserialize<'de> for PermissionEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawPermissionEnvelope::deserialize(deserializer)?;
        if raw.allow_git_hooks_without_prompt && raw.effective_mode != PermissionMode::FullAccess {
            return Err(serde::de::Error::custom(
                "allow_git_hooks_without_prompt requires PermissionMode::FullAccess",
            ));
        }
        Ok(Self {
            effective_mode: raw.effective_mode,
            denied_actions: raw.denied_actions,
            mandatory_approvals: raw.mandatory_approvals,
            allow_git_hooks_without_prompt: raw.allow_git_hooks_without_prompt,
            generation: raw.generation,
        })
    }
}

impl Default for PermissionEnvelope {
    fn default() -> Self {
        Self::from_mode(PermissionMode::Supervised)
    }
}

impl PermissionEnvelope {
    /// Constructs an envelope rooted at `mode` with fail-safe hook gating.
    pub fn from_mode(mode: PermissionMode) -> Self {
        Self {
            effective_mode: mode,
            denied_actions: BTreeSet::new(),
            mandatory_approvals: BTreeSet::new(),
            allow_git_hooks_without_prompt: mode == PermissionMode::FullAccess,
            generation: 0,
        }
    }

    pub const fn effective_mode(&self) -> PermissionMode {
        self.effective_mode
    }

    pub fn denied_actions(&self) -> &BTreeSet<ActionClass> {
        &self.denied_actions
    }

    pub fn mandatory_approvals(&self) -> &BTreeSet<ActionClass> {
        &self.mandatory_approvals
    }

    pub const fn allow_git_hooks_without_prompt(&self) -> bool {
        self.allow_git_hooks_without_prompt
    }

    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Monotonically narrows this envelope by `constraint`.
    pub fn narrow(&self, constraint: &AuthorityConstraint) -> Self {
        let effective_mode = self.effective_mode.clamp(constraint.max_mode);
        let mut denied_actions = self.denied_actions.clone();
        denied_actions.extend(constraint.deny_actions.iter().copied());
        let mut mandatory_approvals = self.mandatory_approvals.clone();
        mandatory_approvals.extend(constraint.require_approval_for.iter().copied());
        let allow_git_hooks_without_prompt = self.allow_git_hooks_without_prompt
            && !constraint.require_git_hook_approval
            && effective_mode == PermissionMode::FullAccess;
        let tightened = effective_mode != self.effective_mode
            || denied_actions.len() != self.denied_actions.len()
            || mandatory_approvals.len() != self.mandatory_approvals.len()
            || allow_git_hooks_without_prompt != self.allow_git_hooks_without_prompt;
        let generation = if tightened || constraint.bump_generation {
            self.generation.saturating_add(1)
        } else {
            self.generation
        };
        Self {
            effective_mode,
            denied_actions,
            mandatory_approvals,
            allow_git_hooks_without_prompt,
            generation,
        }
    }

    /// Symmetric monotonic intersection of two permission envelopes.
    pub fn intersect(&self, other: &Self) -> Self {
        let effective_mode = self.effective_mode.min(other.effective_mode);
        let mut denied_actions = self.denied_actions.clone();
        denied_actions.extend(other.denied_actions.iter().copied());
        let mut mandatory_approvals = self.mandatory_approvals.clone();
        mandatory_approvals.extend(other.mandatory_approvals.iter().copied());
        let allow_git_hooks_without_prompt = self.allow_git_hooks_without_prompt
            && other.allow_git_hooks_without_prompt
            && effective_mode == PermissionMode::FullAccess;
        let base_gen = self.generation.max(other.generation);
        let changed = effective_mode != self.effective_mode
            || effective_mode != other.effective_mode
            || denied_actions.len() != self.denied_actions.len()
            || denied_actions.len() != other.denied_actions.len()
            || mandatory_approvals.len() != self.mandatory_approvals.len()
            || mandatory_approvals.len() != other.mandatory_approvals.len()
            || allow_git_hooks_without_prompt != self.allow_git_hooks_without_prompt
            || allow_git_hooks_without_prompt != other.allow_git_hooks_without_prompt;
        let generation = if changed {
            base_gen.saturating_add(1)
        } else {
            base_gen
        };
        Self {
            effective_mode,
            denied_actions,
            mandatory_approvals,
            allow_git_hooks_without_prompt,
            generation,
        }
    }

    /// Evaluates the canonical authorization decision for `action`.
    pub fn evaluate(&self, action: ActionClass) -> ExecutionDecision {
        if action == ActionClass::HardlineViolation || self.denied_actions.contains(&action) {
            return ExecutionDecision::Deny;
        }
        if action == ActionClass::Unknown {
            return ExecutionDecision::RequireApproval;
        }
        let mut decision = self.effective_mode.baseline_decision(action);
        if action == ActionClass::GitHookExecution && !self.allow_git_hooks_without_prompt {
            decision = decision.combine(ExecutionDecision::RequireApproval);
        }
        if self.mandatory_approvals.contains(&action) {
            decision = decision.combine(ExecutionDecision::RequireApproval);
        }
        decision
    }

    /// Returns `true` when `self` grants no greater permission than `upper`.
    pub fn is_subset_of(&self, upper: &Self) -> bool {
        self.effective_mode <= upper.effective_mode
            && (!self.allow_git_hooks_without_prompt || upper.allow_git_hooks_without_prompt)
            && ActionClass::ALL
                .iter()
                .all(|&action| self.evaluate(action) >= upper.evaluate(action))
    }
}
