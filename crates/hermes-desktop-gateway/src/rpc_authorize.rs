//! Pre-handler JSON-RPC scope, session-ownership and batch authorization (`T3C-5`).

use std::collections::BTreeSet;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::rpc_scope::{policy_for_method, MethodPolicy, RpcScope, SessionBinding};

/// Live caller authorization envelope evaluated before every RPC handler executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcCallerPolicy {
    pub scopes: BTreeSet<RpcScope>,
    /// `None` permits any session; `Some(set)` restricts session-bound RPCs strictly to `set`.
    pub allowed_sessions: Option<BTreeSet<String>>,
    pub revocation_generation: u64,
    /// Monotonic clock deadline in milliseconds.
    pub expires_at_ms: u64,
}

impl RpcCallerPolicy {
    /// The existing socket credential covers the whole profile without a time limit.
    /// It remains revocable. Only a local host-input connection gets [`RpcScope::HostExec`].
    /// Callers with a narrower grant supply their own policy to [`RpcAuthGate::new`].
    #[must_use]
    pub fn for_gateway_connection(allow_host_exec: bool, revocation_generation: u64) -> Self {
        let mut scopes = BTreeSet::from([
            RpcScope::DiagnosticsRead,
            RpcScope::SessionRead,
            RpcScope::SessionCreate,
            RpcScope::SessionWrite,
            RpcScope::SessionInterrupt,
            RpcScope::ApprovalRespond,
            RpcScope::ConfigRead,
            RpcScope::ConfigManage,
            RpcScope::ProviderManage,
        ]);
        if allow_host_exec {
            scopes.insert(RpcScope::HostExec);
            scopes.insert(RpcScope::SkillProposalManage);
        }
        Self {
            scopes,
            allowed_sessions: None,
            revocation_generation,
            expires_at_ms: u64::MAX,
        }
    }
}

/// Live authorization gate attached to a gateway connection.
///
/// Re-evaluates expiry and exact revocation generation on every individual RPC call
/// (including each sequential item inside a JSON-RPC batch).
pub struct RpcAuthGate {
    caller: RpcCallerPolicy,
    active_revocation_gen: Arc<AtomicU64>,
    now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl RpcAuthGate {
    /// Creates a live authorization gate bound to `caller`, a shared revocation counter
    /// and a monotonic millisecond clock source.
    #[must_use]
    pub fn new(
        caller: RpcCallerPolicy,
        active_revocation_gen: Arc<AtomicU64>,
        now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        Self {
            caller,
            active_revocation_gen,
            now_ms,
        }
    }

    /// Creates a production connection gate bound to `active_revocation_gen`'s current generation.
    #[must_use]
    pub fn for_gateway_connection(
        allow_host_exec: bool,
        active_revocation_gen: Arc<AtomicU64>,
    ) -> Self {
        let gen = active_revocation_gen.load(Ordering::Acquire);
        let caller = RpcCallerPolicy::for_gateway_connection(allow_host_exec, gen);
        let origin = std::time::Instant::now();
        Self::new(
            caller,
            active_revocation_gen,
            Arc::new(move || origin.elapsed().as_millis() as u64),
        )
    }

    #[must_use]
    pub fn caller(&self) -> &RpcCallerPolicy {
        &self.caller
    }

    /// Evaluates live authorization for one RPC call immediately before handler dispatch.
    pub fn authorize(
        &self,
        method: &str,
        params: &Map<String, Value>,
    ) -> Result<&'static MethodPolicy, RpcAuthError> {
        let now = (self.now_ms)();
        let active_gen = self.active_revocation_gen.load(Ordering::Acquire);
        authorize_rpc(method, params, &self.caller, now, active_gen)
    }
}

/// Typed denial reasons returned before handler execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcAuthError {
    UnknownMethod(String),
    Expired,
    Revoked { caller_gen: u64, active_gen: u64 },
    MissingScope { method: String, required: RpcScope },
    MissingSessionId(String),
    InvalidSessionId { method: String, reason: String },
    UnauthorizedSession { method: String, session_id: String },
}

impl fmt::Display for RpcAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownMethod(m) => write!(f, "unknown RPC method '{m}'"),
            Self::Expired => write!(f, "caller authorization has expired"),
            Self::Revoked {
                caller_gen,
                active_gen,
            } => write!(
                f,
                "caller authorization generation {caller_gen} does not match active generation {active_gen}"
            ),
            Self::MissingScope { method, required } => {
                write!(f, "caller lacks scope {required:?} for method '{method}'")
            }
            Self::MissingSessionId(m) => {
                write!(f, "session-scoped caller must specify session_id for '{m}'")
            }
            Self::InvalidSessionId { method, reason } => {
                write!(f, "invalid session_id for '{method}': {reason}")
            }
            Self::UnauthorizedSession { method, session_id } => {
                write!(
                    f,
                    "caller is not authorized for session '{session_id}' on '{method}'"
                )
            }
        }
    }
}

impl std::error::Error for RpcAuthError {}

/// Extracts a canonical (non-empty, no leading/trailing whitespace) string session ID.
/// Rejects null, non-string, empty and non-canonical values fail-closed.
fn extract_canonical_session_id<'a>(
    method: &str,
    value: &'a Value,
) -> Result<&'a str, RpcAuthError> {
    let Some(raw) = value.as_str() else {
        return Err(RpcAuthError::InvalidSessionId {
            method: method.to_owned(),
            reason: "session_id must be a non-empty string".into(),
        });
    };
    if raw.is_empty() || raw != raw.trim() {
        return Err(RpcAuthError::InvalidSessionId {
            method: method.to_owned(),
            reason: "session_id must be non-empty and canonical (no surrounding whitespace)".into(),
        });
    }
    Ok(raw)
}

/// Authorizes a single JSON-RPC call before handler execution, enforcing exact
/// revocation-generation equality, expiry boundary, explicit method scope and
/// canonical session ownership.
pub fn authorize_rpc(
    method: &str,
    params: &Map<String, Value>,
    caller: &RpcCallerPolicy,
    now_ms: u64,
    active_revocation_gen: u64,
) -> Result<&'static MethodPolicy, RpcAuthError> {
    if caller.revocation_generation != active_revocation_gen {
        return Err(RpcAuthError::Revoked {
            caller_gen: caller.revocation_generation,
            active_gen: active_revocation_gen,
        });
    }
    if now_ms >= caller.expires_at_ms {
        return Err(RpcAuthError::Expired);
    }
    let policy =
        policy_for_method(method).ok_or_else(|| RpcAuthError::UnknownMethod(method.to_owned()))?;
    if !caller.scopes.contains(&policy.scope) {
        return Err(RpcAuthError::MissingScope {
            method: method.to_owned(),
            required: policy.scope,
        });
    }
    match policy.session_binding {
        SessionBinding::None => {}
        SessionBinding::RequiredParam(key) => {
            let value = params
                .get(key)
                .ok_or_else(|| RpcAuthError::MissingSessionId(method.to_owned()))?;
            let sid = extract_canonical_session_id(method, value)?;
            if let Some(ref allowed) = caller.allowed_sessions {
                if !allowed.contains(sid) {
                    return Err(RpcAuthError::UnauthorizedSession {
                        method: method.to_owned(),
                        session_id: sid.to_owned(),
                    });
                }
            }
        }
        SessionBinding::OptionalParam(key) => {
            if let Some(value) = params.get(key) {
                let sid = extract_canonical_session_id(method, value)?;
                if let Some(ref allowed) = caller.allowed_sessions {
                    if !allowed.contains(sid) {
                        return Err(RpcAuthError::UnauthorizedSession {
                            method: method.to_owned(),
                            session_id: sid.to_owned(),
                        });
                    }
                }
            }
        }
    }
    Ok(policy)
}

/// Strictly interleaves live per-item authorization and execution for a JSON-RPC batch.
///
/// Queries `live_state()` immediately before each item executes so revocation or expiry
/// triggered by an earlier item denies subsequent items before their handler can run.
pub fn execute_batch_authorized<T>(
    requests: &[(&str, &Map<String, Value>)],
    caller: &RpcCallerPolicy,
    mut live_state: impl FnMut() -> (u64, u64),
    mut run: impl FnMut(&str, &Map<String, Value>, &'static MethodPolicy) -> T,
) -> Vec<Result<T, RpcAuthError>> {
    let mut out = Vec::with_capacity(requests.len());
    for (method, params) in requests {
        let (now_ms, active_revocation_gen) = live_state();
        match authorize_rpc(method, params, caller, now_ms, active_revocation_gen) {
            Ok(policy) => out.push(Ok(run(method, params, policy))),
            Err(err) => out.push(Err(err)),
        }
    }
    out
}

#[cfg(test)]
#[path = "rpc_authorize_tests.rs"]
mod tests;
