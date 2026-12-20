//! Narrowing-only authorization grants with monotonic delegation and revocation (`T3C-5`).
//!
//! Enforces `G_child ⊆ G_parent` across scopes, session boundaries, expiration,
//! delegation depth and revocation generation. Overbroad delegation requests are
//! rejected explicitly rather than silently reduced so authorization mistakes
//! remain visible.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Explicit authorization scopes for external and delegated callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantScope {
    SessionRead,
    SessionWrite,
    ToolApprove,
    CheckpointManage,
    PolicyRead,
    DiagnosticsRead,
    GatewayAdmin,
}

/// Typed failure modes for grant delegation and authorization checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantError {
    EmptyScopes,
    ScopeWidening(GrantScope),
    SessionWidening(String),
    ExpiryWidening { requested_ms: u64, parent_ms: u64 },
    DelegationDepthExhausted,
    DelegationDepthWidening { requested: u8, max_allowed: u8 },
    Expired,
    Revoked { grant_gen: u64, active_gen: u64 },
    UnauthorizedScope(GrantScope),
    UnauthorizedSession(String),
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyScopes => write!(f, "grant must contain at least one scope"),
            Self::ScopeWidening(s) => write!(f, "cannot delegate scope {s:?} absent from parent"),
            Self::SessionWidening(s) => {
                write!(
                    f,
                    "cannot delegate access to session '{s}' outside parent boundary"
                )
            }
            Self::ExpiryWidening {
                requested_ms,
                parent_ms,
            } => write!(
                f,
                "child expiry {requested_ms}ms exceeds parent expiry {parent_ms}ms"
            ),
            Self::DelegationDepthExhausted => write!(f, "parent grant delegation depth exhausted"),
            Self::DelegationDepthWidening {
                requested,
                max_allowed,
            } => write!(
                f,
                "requested delegation depth {requested} exceeds parent allowance {max_allowed}"
            ),
            Self::Expired => write!(f, "authorization grant has expired"),
            Self::Revoked {
                grant_gen,
                active_gen,
            } => write!(
                f,
                "authorization grant generation {grant_gen} does not match active {active_gen}"
            ),
            Self::UnauthorizedScope(s) => write!(f, "grant lacks required scope {s:?}"),
            Self::UnauthorizedSession(s) => write!(f, "grant is not authorized for session '{s}'"),
        }
    }
}

impl std::error::Error for GrantError {}

/// Parameters for creating a narrowed child grant from a parent [`AuthGrant`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateRequest {
    pub grant_id: String,
    pub scopes: BTreeSet<GrantScope>,
    pub allowed_sessions: Option<BTreeSet<String>>,
    pub max_delegation_depth: u8,
    pub expires_at_ms: u64,
}

/// Scoped, time-bounded, revocable authorization grant.
///
/// Authority-bearing fields are private and `Deserialize` is intentionally omitted
/// so grants can only be constructed through checked root issuance or narrowing
/// [`AuthGrant::delegate`] calls within a trusted process boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthGrant {
    grant_id: String,
    parent_grant_id: Option<String>,
    scopes: BTreeSet<GrantScope>,
    /// `None` means unrestricted by session; `Some(set)` confines access strictly to `set`.
    allowed_sessions: Option<BTreeSet<String>>,
    revocation_generation: u64,
    max_delegation_depth: u8,
    /// Process-local monotonic clock deadline in milliseconds (deterministic seam for testing).
    expires_at_ms: u64,
}

impl AuthGrant {
    /// Returns the grant identifier.
    #[must_use]
    pub fn grant_id(&self) -> &str {
        &self.grant_id
    }

    /// Returns the parent grant identifier, if delegated.
    #[must_use]
    pub fn parent_grant_id(&self) -> Option<&str> {
        self.parent_grant_id.as_deref()
    }

    /// Returns the authorized scopes.
    #[must_use]
    pub fn scopes(&self) -> &BTreeSet<GrantScope> {
        &self.scopes
    }

    /// Returns the allowed session set, or `None` if unrestricted by session.
    #[must_use]
    pub fn allowed_sessions(&self) -> Option<&BTreeSet<String>> {
        self.allowed_sessions.as_ref()
    }

    /// Returns the revocation generation bound to this grant.
    #[must_use]
    pub fn revocation_generation(&self) -> u64 {
        self.revocation_generation
    }

    /// Returns the remaining delegation depth.
    #[must_use]
    pub fn max_delegation_depth(&self) -> u8 {
        self.max_delegation_depth
    }

    /// Returns the process-local monotonic expiration deadline in milliseconds.
    #[must_use]
    pub fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms
    }
    /// Creates a root authorization grant. Rejects empty scopes or already-expired deadlines.
    pub fn new_root(
        grant_id: impl Into<String>,
        scopes: BTreeSet<GrantScope>,
        allowed_sessions: Option<BTreeSet<String>>,
        revocation_generation: u64,
        max_delegation_depth: u8,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<Self, GrantError> {
        if scopes.is_empty() {
            return Err(GrantError::EmptyScopes);
        }
        if expires_at_ms <= now_ms {
            return Err(GrantError::Expired);
        }
        Ok(Self {
            grant_id: grant_id.into(),
            parent_grant_id: None,
            scopes,
            allowed_sessions,
            revocation_generation,
            max_delegation_depth,
            expires_at_ms,
        })
    }

    /// Checks whether this grant is currently valid against `now_ms` and `active_revocation_gen`.
    /// Requires exact epoch equality so both stale and future generations fail closed.
    pub fn check_live(&self, now_ms: u64, active_revocation_gen: u64) -> Result<(), GrantError> {
        if self.revocation_generation != active_revocation_gen {
            return Err(GrantError::Revoked {
                grant_gen: self.revocation_generation,
                active_gen: active_revocation_gen,
            });
        }
        if now_ms >= self.expires_at_ms {
            return Err(GrantError::Expired);
        }
        Ok(())
    }

    /// Authorizes `scope` (and optional `session_id`) against this grant.
    pub fn authorize(
        &self,
        scope: GrantScope,
        session_id: Option<&str>,
        now_ms: u64,
        active_revocation_gen: u64,
    ) -> Result<(), GrantError> {
        self.check_live(now_ms, active_revocation_gen)?;
        if !self.scopes.contains(&scope) {
            return Err(GrantError::UnauthorizedScope(scope));
        }
        if let Some(ref allowed) = self.allowed_sessions {
            match session_id {
                Some(sid) if allowed.contains(sid) => {}
                Some(sid) => return Err(GrantError::UnauthorizedSession(sid.to_owned())),
                None => return Err(GrantError::UnauthorizedSession("<unspecified>".into())),
            }
        }
        Ok(())
    }

    /// Delegates a strictly narrowed child grant. Rejects any widening of scope,
    /// session set, expiration, or delegation depth rather than silently clamping.
    pub fn delegate(
        &self,
        req: DelegateRequest,
        now_ms: u64,
        active_revocation_gen: u64,
    ) -> Result<Self, GrantError> {
        self.check_live(now_ms, active_revocation_gen)?;
        if self.max_delegation_depth == 0 {
            return Err(GrantError::DelegationDepthExhausted);
        }
        if req.scopes.is_empty() {
            return Err(GrantError::EmptyScopes);
        }
        for scope in &req.scopes {
            if !self.scopes.contains(scope) {
                return Err(GrantError::ScopeWidening(*scope));
            }
        }
        if req.expires_at_ms > self.expires_at_ms {
            return Err(GrantError::ExpiryWidening {
                requested_ms: req.expires_at_ms,
                parent_ms: self.expires_at_ms,
            });
        }
        if req.expires_at_ms <= now_ms {
            return Err(GrantError::Expired);
        }
        if let Some(ref parent_sessions) = self.allowed_sessions {
            match &req.allowed_sessions {
                None => return Err(GrantError::SessionWidening("*".into())),
                Some(child_sessions) => {
                    for sid in child_sessions {
                        if !parent_sessions.contains(sid) {
                            return Err(GrantError::SessionWidening(sid.clone()));
                        }
                    }
                }
            }
        }
        let max_allowed = self.max_delegation_depth - 1;
        if req.max_delegation_depth > max_allowed {
            return Err(GrantError::DelegationDepthWidening {
                requested: req.max_delegation_depth,
                max_allowed,
            });
        }
        Ok(Self {
            grant_id: req.grant_id,
            parent_grant_id: Some(self.grant_id.clone()),
            scopes: req.scopes,
            allowed_sessions: req.allowed_sessions,
            revocation_generation: self.revocation_generation,
            max_delegation_depth: req.max_delegation_depth,
            expires_at_ms: req.expires_at_ms,
        })
    }
}

#[cfg(test)]
#[path = "grants_tests.rs"]
mod tests;
