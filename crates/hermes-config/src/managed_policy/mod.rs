//! Machine-level fail-closed managed policy (`T3C-3` / PR 02).
//!
//! Enforces a strict, typed `schema_version = 1` policy file loaded from an
//! OS-trusted location with handle-bound ownership/ACL verification, rejecting
//! unknown fields, duplicate JSON keys, invalid versions, symlinks/reparse
//! points and untrusted permissions. Effective authority is always the
//! monotonic intersection with `hermes_core::authority::ExecutionAuthority`.

pub mod effective;
pub mod loader;
pub mod schema;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_acl;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_platform;

pub use effective::{
    apply_managed_policy, is_provider_allowed, remote_access_allowed, telemetry_allowed,
    zero_data_retention_required,
};
pub use loader::{
    default_managed_policy_path, load_managed_policy, load_managed_policy_with, PolicyFs,
    SystemPolicyFs,
};
pub use schema::{
    parse_managed_policy_json, ManagedPolicy, ManagedPolicyError, ManagedPolicyLimits,
    MANAGED_POLICY_SCHEMA_VERSION, MAX_POLICY_BYTES,
};
