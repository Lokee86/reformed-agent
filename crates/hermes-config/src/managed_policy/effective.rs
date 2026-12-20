//! Monotonic intersection of machine-level managed policy with execution authority.

use hermes_core::authority::{ExecutionAuthority, PermissionEnvelope};

use super::schema::ManagedPolicy;

/// Intersects `authority` with the ceiling imposed by `policy`.
///
/// Monotonic: never expands permission mode or grants hook/tool authority beyond
/// what `authority` already permits.
#[must_use]
pub fn apply_managed_policy(
    authority: &ExecutionAuthority,
    policy: &ManagedPolicy,
) -> ExecutionAuthority {
    let Some(max_mode) = policy.limits.max_permission_mode else {
        return authority.clone();
    };
    authority.intersect_permissions(&PermissionEnvelope::from_mode(max_mode))
}

/// Returns whether `provider` is permitted under an optional managed policy.
///
/// When `allowed_providers` is `Some(list)`, only providers matching an entry
/// (ASCII case-insensitive) are permitted; an empty list denies all providers.
#[must_use]
pub fn is_provider_allowed(policy: Option<&ManagedPolicy>, provider: &str) -> bool {
    let Some(allowlist) = policy.and_then(|p| p.limits.allowed_providers.as_ref()) else {
        return true;
    };
    let needle = provider.trim().to_ascii_lowercase();
    allowlist.iter().any(|p| p == &needle)
}

/// Returns effective remote-access allowance (policy `false` cannot be overridden).
#[must_use]
pub fn remote_access_allowed(policy: Option<&ManagedPolicy>, requested: bool) -> bool {
    let permitted = policy
        .and_then(|p| p.limits.allow_remote_access)
        .unwrap_or(true);
    requested && permitted
}

/// Returns effective telemetry allowance (policy `false` cannot be overridden).
#[must_use]
pub fn telemetry_allowed(policy: Option<&ManagedPolicy>, requested: bool) -> bool {
    let permitted = policy.and_then(|p| p.limits.telemetry).unwrap_or(true);
    requested && permitted
}

/// Returns effective Zero Data Retention requirement (policy `true` cannot be overridden).
#[must_use]
pub fn zero_data_retention_required(policy: Option<&ManagedPolicy>, requested: bool) -> bool {
    let mandated = policy
        .and_then(|p| p.limits.require_zero_data_retention)
        .unwrap_or(false);
    requested || mandated
}
