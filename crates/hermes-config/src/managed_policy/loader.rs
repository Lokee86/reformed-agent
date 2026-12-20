//! Fail-closed OS-trusted managed policy loader and injectable filesystem seam.

use std::path::{Path, PathBuf};

use super::schema::{
    parse_managed_policy_json, ManagedPolicy, ManagedPolicyError, MAX_POLICY_BYTES,
};

/// Deterministic filesystem seam for verifying OS trust and reading policy bytes.
pub trait PolicyFs {
    /// Verifies that `path` and its ancestry satisfy OS trust requirements and
    /// reads up to `max_bytes`. Returns `Ok(None)` ONLY when the policy file is
    /// genuinely absent from a trusted location.
    fn verify_and_read(
        &self,
        path: &Path,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, ManagedPolicyError>;
}

/// Production OS-backed managed policy filesystem verifier.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemPolicyFs;

impl PolicyFs for SystemPolicyFs {
    fn verify_and_read(
        &self,
        path: &Path,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, ManagedPolicyError> {
        #[cfg(unix)]
        {
            super::unix::verify_and_read_unix(path, max_bytes)
        }
        #[cfg(windows)]
        {
            super::windows::verify_and_read_windows(path, max_bytes)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (path, max_bytes);
            Err(ManagedPolicyError::UntrustedLocation(
                "managed policy trust verification is unsupported on this platform".into(),
            ))
        }
    }
}

/// Returns the default OS-trusted machine policy file path.
pub fn default_managed_policy_path() -> Result<PathBuf, ManagedPolicyError> {
    #[cfg(target_os = "macos")]
    {
        Ok(PathBuf::from(
            "/Library/Application Support/ReformedAgent/policy.json",
        ))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Ok(PathBuf::from("/etc/reformed-agent/policy.json"))
    }
    #[cfg(windows)]
    {
        let base = super::windows::resolve_program_data_dir()?;
        Ok(base.join("ReformedAgent").join("policy.json"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(ManagedPolicyError::UntrustedLocation(
            "managed policy discovery is unsupported on this platform".into(),
        ))
    }
}

/// Loads and validates the machine-level managed policy from the default OS path.
pub fn load_managed_policy() -> Result<Option<ManagedPolicy>, ManagedPolicyError> {
    let path = default_managed_policy_path()?;
    load_managed_policy_with(&path, &SystemPolicyFs)
}

/// Loads and validates a managed policy from `path` using `fs`.
///
/// Returns `Ok(None)` only when the policy file is genuinely absent from a
/// trusted location; all trust, I/O, size, JSON and schema violations fail closed.
pub fn load_managed_policy_with(
    path: &Path,
    fs: &dyn PolicyFs,
) -> Result<Option<ManagedPolicy>, ManagedPolicyError> {
    let Some(bytes) = fs.verify_and_read(path, MAX_POLICY_BYTES)? else {
        return Ok(None);
    };
    if bytes.len() as u64 > MAX_POLICY_BYTES {
        return Err(ManagedPolicyError::TooLarge {
            bytes: bytes.len() as u64,
            limit: MAX_POLICY_BYTES,
        });
    }
    let raw = String::from_utf8(bytes)
        .map_err(|_| ManagedPolicyError::InvalidJson("policy file is not valid UTF-8".into()))?;
    parse_managed_policy_json(&raw).map(Some)
}
