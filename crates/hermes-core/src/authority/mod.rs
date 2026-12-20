//! Centralised execution authority and field-specific opaque identifier contract (V1-1B).
//!
//! `V1-1B` owns all authoritative execution-permission decisions; `C2C-3` attaches
//! a durable hash-chained ledger writer via [`AuthorityDecisionSink`] without
//! introducing a second policy engine.

mod decision;
mod permission;
#[cfg(test)]
mod permission_tests;
pub use decision::*;
pub use permission::*;

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

/// Origin surface that initiated an execution turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOrigin {
    Cli,
    Gateway,
    Cron,
    Webhook,
    Subagent,
    Desktop,
}

impl ExecutionOrigin {
    pub const fn principal_kind(self) -> PrincipalKind {
        match self {
            Self::Cli => PrincipalKind::Cli,
            Self::Gateway => PrincipalKind::Gateway,
            Self::Cron => PrincipalKind::Cron,
            Self::Webhook => PrincipalKind::Webhook,
            Self::Subagent => PrincipalKind::Subagent,
            Self::Desktop => PrincipalKind::Desktop,
        }
    }
}

/// Whether a live human operator is interactively attending the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionAttendance {
    /// No interactive human present (cron, webhook, headless background, or unknown).
    Unattended = 0,
    /// Positively established interactive human operator present.
    Interactive = 1,
}

/// Command approval policy for an execution authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Dangerous commands require explicit interactive approval (or fail closed if unattended).
    Strict = 0,
    /// Explicit operator-configured cron approval for recoverable commands only.
    /// Never permits ship-code, Windows approval-floor commands, or `/yolo`.
    CronRecoverableApprove = 1,
    /// Admin-private interactive auto-approval enabled (`/yolo`).
    Yolo = 2,
}

/// Network reachability policy for an execution authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    /// Loopback / local-only endpoints permitted.
    LocalOnly = 0,
    /// Restricted allowlisted external endpoints permitted.
    Restricted = 1,
    /// Standard outbound network permitted.
    Full = 2,
}

/// Closed policy revision identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyRevision {
    V1,
}

impl PolicyRevision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "v1",
        }
    }
}

/// Scoped principal namespace preventing cross-origin collisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    Cli,
    Gateway,
    Cron,
    Webhook,
    Subagent,
    Desktop,
}

impl PrincipalKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Gateway => "gateway",
            Self::Cron => "cron",
            Self::Webhook => "webhook",
            Self::Subagent => "subagent",
            Self::Desktop => "desktop",
        }
    }
}

pub(crate) fn sha256_16hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn is_lower_hex_16(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_opaque_hashed(s: &str, allowed_prefixes: &[&str]) -> bool {
    let Some((prefix, rest)) = s.split_once(":sha256:") else {
        return false;
    };
    allowed_prefixes.contains(&prefix) && is_lower_hex_16(rest)
}

/// Validates a trusted opaque identifier used in audit records (e.g. `<ns>:sha256:<16hex>`
/// or strict lowercase ASCII `[a-z0-9._:-]` within 1..=64 bytes).
pub fn validate_audit_token(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 64 {
        return Err("opaque identifier must be 1..=64 ASCII characters".to_string());
    }
    if value.contains("://") {
        return Err("opaque identifier must not contain a URL scheme".to_string());
    }
    if !value.bytes().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b':' | b'-')
    }) {
        return Err("opaque identifier must use lowercase ASCII [a-z0-9._:-]".to_string());
    }
    Ok(())
}

/// Non-secret, non-colliding scoped principal identifier (`<kind>:sha256:<16hex>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct PrincipalId(String);

impl PrincipalId {
    /// Derives a deterministic, non-colliding opaque principal ID without storing raw caller text.
    pub fn opaque(kind: PrincipalKind, raw_subject: &str) -> Self {
        Self(format!(
            "{}:sha256:{}",
            kind.as_str(),
            sha256_16hex(raw_subject)
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for PrincipalId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if !is_valid_opaque_hashed(
            &raw,
            &["cli", "gateway", "cron", "webhook", "subagent", "desktop"],
        ) {
            return Err(serde::de::Error::custom(
                "principal must match <origin>:sha256:<16 lowercase hex>",
            ));
        }
        Ok(Self(raw))
    }
}

/// Validated Hermes profile identifier (`default` or `profile:sha256:<16hex>` or strict `[a-z0-9_-]{1,32}`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ProfileId(String);

impl ProfileId {
    pub fn default_profile() -> Self {
        Self("default".to_string())
    }

    pub fn try_new(raw: &str) -> Result<Self, String> {
        if raw.is_empty() || raw.len() > 32 {
            return Err("profile_id must be 1..=32 characters".into());
        }
        if !raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        {
            return Err("profile_id must match [a-z0-9_-]{1,32}".into());
        }
        Ok(Self(raw.to_string()))
    }

    /// Deterministically hashes an arbitrary profile label into a non-colliding opaque profile ID.
    pub fn opaque(raw: &str) -> Self {
        if raw == "default" {
            return Self::default_profile();
        }
        Self(format!("profile:sha256:{}", sha256_16hex(raw)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ProfileId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if is_valid_opaque_hashed(&raw, &["profile"]) || Self::try_new(&raw).is_ok() {
            return Ok(Self(raw));
        }
        Err(serde::de::Error::custom(
            "profile_id must be [a-z0-9_-]{1,32} or profile:sha256:<16 lowercase hex>",
        ))
    }
}

/// Closed request identifier scope preventing unparseable `RequestId` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestScope {
    Cmd,
    Yolo,
    Req,
}

impl RequestScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cmd => "cmd",
            Self::Yolo => "yolo",
            Self::Req => "req",
        }
    }
}

/// Non-secret request correlation identifier (`<scope>:<uuid>` or `<scope>:sha256:<16hex>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct RequestId(String);

impl RequestId {
    pub fn generate(scope: RequestScope) -> Self {
        Self(format!("{}:{}", scope.as_str(), uuid::Uuid::new_v4()))
    }

    pub fn opaque(scope: RequestScope, raw_key: &str) -> Self {
        Self(format!(
            "{}:sha256:{}",
            scope.as_str(),
            sha256_16hex(raw_key)
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for RequestId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if is_valid_opaque_hashed(&raw, &["cmd", "yolo", "req"]) {
            return Ok(Self(raw));
        }
        if let Some((prefix, rest)) = raw.split_once(':') {
            if matches!(prefix, "cmd" | "yolo" | "req") && uuid::Uuid::parse_str(rest).is_ok() {
                return Ok(Self(raw));
            }
        }
        Err(serde::de::Error::custom(
            "request_id must match <cmd|yolo|req>:(<uuid>|sha256:<16hex>)",
        ))
    }
}

/// Immutable execution authority bound to a turn or delegated child task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutionAuthority {
    origin: ExecutionOrigin,
    principal: PrincipalId,
    profile_id: ProfileId,
    attendance: ExecutionAttendance,
    approval_policy: ApprovalPolicy,
    network_policy: NetworkPolicy,
    #[serde(default)]
    permission_envelope: PermissionEnvelope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExecutionAuthority {
    origin: ExecutionOrigin,
    principal: PrincipalId,
    profile_id: ProfileId,
    attendance: ExecutionAttendance,
    approval_policy: ApprovalPolicy,
    network_policy: NetworkPolicy,
    #[serde(default)]
    permission_envelope: PermissionEnvelope,
}

impl<'de> Deserialize<'de> for ExecutionAuthority {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawExecutionAuthority::deserialize(deserializer)?;
        Self::try_new_with_permissions(
            raw.origin,
            raw.principal,
            raw.profile_id,
            raw.attendance,
            raw.approval_policy,
            raw.network_policy,
            raw.permission_envelope,
        )
        .map_err(serde::de::Error::custom)
    }
}

impl ExecutionAuthority {
    /// Fallible constructor enforcing all invariants without silent coercion.
    pub fn try_new(
        origin: ExecutionOrigin,
        principal: PrincipalId,
        profile_id: ProfileId,
        attendance: ExecutionAttendance,
        approval_policy: ApprovalPolicy,
        network_policy: NetworkPolicy,
    ) -> Result<Self, String> {
        Self::try_new_with_permissions(
            origin,
            principal,
            profile_id,
            attendance,
            approval_policy,
            network_policy,
            PermissionEnvelope::default(),
        )
    }

    /// Trusted initial constructor binding an explicit [`PermissionEnvelope`].
    /// Subsequent modifications on an existing authority must use monotonic narrowing.
    pub fn try_new_with_permissions(
        origin: ExecutionOrigin,
        principal: PrincipalId,
        profile_id: ProfileId,
        attendance: ExecutionAttendance,
        approval_policy: ApprovalPolicy,
        network_policy: NetworkPolicy,
        permission_envelope: PermissionEnvelope,
    ) -> Result<Self, String> {
        if attendance == ExecutionAttendance::Unattended && approval_policy == ApprovalPolicy::Yolo
        {
            return Err("unattended execution authority cannot hold ApprovalPolicy::Yolo".into());
        }
        if approval_policy == ApprovalPolicy::CronRecoverableApprove
            && origin != ExecutionOrigin::Cron
        {
            return Err("CronRecoverableApprove is valid only for ExecutionOrigin::Cron".into());
        }
        if attendance == ExecutionAttendance::Unattended
            && permission_envelope.effective_mode() == PermissionMode::FullAccess
        {
            return Err(
                "unattended execution authority cannot hold PermissionMode::FullAccess".into(),
            );
        }
        Ok(Self {
            origin,
            principal,
            profile_id,
            attendance,
            approval_policy,
            network_policy,
            permission_envelope,
        })
    }

    /// Constructs a valid execution authority, clamping invalid policy combinations to `Strict`.
    pub fn new(
        origin: ExecutionOrigin,
        principal: PrincipalId,
        profile_id: ProfileId,
        attendance: ExecutionAttendance,
        approval_policy: ApprovalPolicy,
        network_policy: NetworkPolicy,
    ) -> Self {
        let effective_approval = match (origin, attendance, approval_policy) {
            (_, ExecutionAttendance::Unattended, ApprovalPolicy::Yolo) => ApprovalPolicy::Strict,
            (o, _, ApprovalPolicy::CronRecoverableApprove) if o != ExecutionOrigin::Cron => {
                ApprovalPolicy::Strict
            }
            (_, _, p) => p,
        };
        Self {
            origin,
            principal,
            profile_id,
            attendance,
            approval_policy: effective_approval,
            network_policy,
            permission_envelope: PermissionEnvelope::default(),
        }
    }

    /// Derives a child authority whose privileges are monotonically bounded by `self`.
    pub fn narrow_for_child(
        &self,
        child_origin: ExecutionOrigin,
        requested_attendance: ExecutionAttendance,
        requested_approval: ApprovalPolicy,
        requested_network: NetworkPolicy,
    ) -> Self {
        let attendance = self.attendance.min(requested_attendance);
        let bounded = self.approval_policy.min(requested_approval);
        let approval_policy = match (child_origin, attendance, bounded) {
            (_, ExecutionAttendance::Unattended, ApprovalPolicy::Yolo) => ApprovalPolicy::Strict,
            (o, _, ApprovalPolicy::CronRecoverableApprove) if o != ExecutionOrigin::Cron => {
                ApprovalPolicy::Strict
            }
            (_, _, p) => p,
        };
        let network_policy = self.network_policy.min(requested_network);
        let permission_envelope = if attendance == ExecutionAttendance::Unattended {
            self.permission_envelope.narrow(&AuthorityConstraint {
                max_mode: PermissionMode::Auto,
                ..AuthorityConstraint::default()
            })
        } else {
            self.permission_envelope.clone()
        };
        Self {
            origin: child_origin,
            principal: self.principal.clone(),
            profile_id: self.profile_id.clone(),
            attendance,
            approval_policy,
            network_policy,
            permission_envelope,
        }
    }

    pub fn origin(&self) -> ExecutionOrigin {
        self.origin
    }
    pub fn principal(&self) -> &PrincipalId {
        &self.principal
    }
    pub fn profile_id(&self) -> &ProfileId {
        &self.profile_id
    }
    pub fn attendance(&self) -> ExecutionAttendance {
        self.attendance
    }
    pub fn approval_policy(&self) -> ApprovalPolicy {
        self.approval_policy
    }
    pub fn network_policy(&self) -> NetworkPolicy {
        self.network_policy
    }
    pub fn is_unattended(&self) -> bool {
        self.attendance == ExecutionAttendance::Unattended
    }
    pub fn allows_yolo(&self) -> bool {
        self.attendance == ExecutionAttendance::Interactive
            && self.approval_policy == ApprovalPolicy::Yolo
    }
    pub fn allows_cron_recoverable_approve(&self) -> bool {
        self.origin == ExecutionOrigin::Cron
            && self.attendance == ExecutionAttendance::Unattended
            && self.approval_policy == ApprovalPolicy::CronRecoverableApprove
    }
    pub fn permission_envelope(&self) -> &PermissionEnvelope {
        &self.permission_envelope
    }
    /// Monotonically narrows this authority's permission envelope by `constraint`.
    pub fn narrow_permissions(&self, constraint: &AuthorityConstraint) -> Self {
        let mut next = self.clone();
        next.permission_envelope = self.permission_envelope.narrow(constraint);
        next
    }
    /// Monotonically intersects this authority's permission envelope with `other`.
    /// Cannot widen mode, remove denials/approvals, restore hooks, or roll back generation.
    pub fn intersect_permissions(&self, other: &PermissionEnvelope) -> Self {
        let mut next = self.clone();
        next.permission_envelope = self.permission_envelope.intersect(other);
        next
    }
    /// Evaluates the canonical execution decision for `action`.
    pub fn evaluate_action(&self, action: ActionClass) -> ExecutionDecision {
        self.permission_envelope.evaluate(action)
    }
}
