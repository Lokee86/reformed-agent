//! Pinned provenance and unconditional revocation admission for skills.
//!
//! Extends the OS-trusted managed-policy boundary (`hermes_config::managed_policy::PolicyFs`)
//! with an optional machine-level `skill-admission.json` policy. Absent policy returns
//! `Ok(None)`; malformed, unreadable or untrusted configured policy fails closed.
//! Revocations ALWAYS take unconditional precedence over pins, caches and user config.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use ed25519_dalek::VerifyingKey;
use hermes_config::managed_policy::{
    default_managed_policy_path, ManagedPolicyError, PolicyFs, SystemPolicyFs, MAX_POLICY_BYTES,
};
use serde::{Deserialize, Serialize};

#[path = "admission_auth.rs"]
mod auth;
#[path = "admission_canon.rs"]
mod canon;
#[cfg(test)]
#[path = "admission_fs_tests.rs"]
mod fs_tests;
#[path = "admission_fs.rs"]
mod fs_verify;
#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;

pub use auth::{sign_provenance_attestation, SkillProvenanceAttestation, VerifiedSkillProvenance};
pub use canon::{
    canonicalize_commit_sha, canonicalize_repo_url, canonicalize_sha256, canonicalize_skill_id,
    canonicalize_subdir,
};
pub use fs_verify::{
    list_anchored_dir_entries, read_anchored_regular_file, read_and_fingerprint_skill_dir,
    read_and_fingerprint_skill_under_root, AnchoredDir, GitEntry, VerifiedSkillBundle,
    MAX_SKILL_DIR_COUNT, MAX_SKILL_DIR_DEPTH, MAX_SKILL_TOTAL_ENTRIES,
};

use canon::{decode_fixed_hex, sha256_hex, NoDupJson};

/// Only supported skill admission policy schema version in V1.
pub const SKILL_ADMISSION_SCHEMA_VERSION: u32 = 1;
const SKILL_ADMISSION_FILENAME: &str = "skill-admission.json";
const MAX_ADMISSION_CACHE_ENTRIES: usize = 1024;

/// Fail-closed admission error variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionError {
    PolicyLoad(String),
    InvalidPolicy(String),
    InvalidInput(String),
    UnsafeFile(String),
    BudgetExceeded(String),
    Io(String),
    Revoked { reason: String },
    UnverifiableProvenance(String),
    PinMismatch(String),
    UnpinnedSkill(String),
}

impl fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PolicyLoad(m) => write!(f, "skill admission policy load failed: {m}"),
            Self::InvalidPolicy(m) => write!(f, "invalid skill admission policy: {m}"),
            Self::InvalidInput(m) => write!(f, "invalid skill admission input: {m}"),
            Self::UnsafeFile(m) => write!(f, "unsafe skill file: {m}"),
            Self::BudgetExceeded(m) => write!(f, "skill bundle budget exceeded: {m}"),
            Self::Io(m) => write!(f, "skill admission I/O error: {m}"),
            Self::Revoked { reason } => write!(f, "skill revoked by admission policy: {reason}"),
            Self::UnverifiableProvenance(m) => {
                write!(f, "skill provenance unverifiable under policy: {m}")
            }
            Self::PinMismatch(m) => write!(f, "skill provenance pin mismatch: {m}"),
            Self::UnpinnedSkill(id) => write!(f, "unpinned skill '{id}' denied by policy"),
        }
    }
}

impl std::error::Error for AdmissionError {}

impl From<ManagedPolicyError> for AdmissionError {
    fn from(err: ManagedPolicyError) -> Self {
        Self::PolicyLoad(err.to_string())
    }
}

impl From<std::io::Error> for AdmissionError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Pinned provenance and exact full-content SHA-256 requirement for a skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillProvenancePin {
    pub skill_id: String,
    #[serde(default)]
    pub repo_url: Option<String>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub subdir: Option<String>,
    pub content_sha256: String,
}

/// Unconditional revocation rule matching any populated criterion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillRevocation {
    #[serde(default)]
    pub skill_id: Option<String>,
    #[serde(default)]
    pub content_sha256: Option<String>,
    #[serde(default)]
    pub repo_url: Option<String>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    pub reason: String,
}

/// Validated, immutable machine-level skill admission policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillAdmissionPolicy {
    schema_version: u32,
    require_pinned: bool,
    trusted_provenance_keys: Vec<[u8; 32]>,
    pins: Vec<SkillProvenancePin>,
    revocations: Vec<SkillRevocation>,
    policy_sha256: String,
}

impl SkillAdmissionPolicy {
    #[must_use]
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    #[must_use]
    pub fn require_pinned(&self) -> bool {
        self.require_pinned
    }

    #[must_use]
    pub fn trusted_provenance_keys(&self) -> &[[u8; 32]] {
        &self.trusted_provenance_keys
    }

    #[must_use]
    pub fn pins(&self) -> &[SkillProvenancePin] {
        &self.pins
    }

    #[must_use]
    pub fn revocations(&self) -> &[SkillRevocation] {
        &self.revocations
    }

    #[must_use]
    pub fn policy_sha256(&self) -> &str {
        &self.policy_sha256
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdmissionPolicy {
    schema_version: u32,
    #[serde(default)]
    require_pinned: bool,
    #[serde(default)]
    trusted_provenance_keys: Vec<String>,
    #[serde(default)]
    pins: Vec<SkillProvenancePin>,
    #[serde(default)]
    revocations: Vec<SkillRevocation>,
}

/// Positive admission outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionDecision {
    AllowedNoPolicy,
    AllowedPinned,
    AllowedUnpinned,
}

/// Returns the default OS-trusted path for `skill-admission.json` alongside managed `policy.json`.
pub fn default_skill_admission_policy_path() -> Result<PathBuf, AdmissionError> {
    Ok(default_managed_policy_path()?.with_file_name(SKILL_ADMISSION_FILENAME))
}

/// Loads the optional OS-trusted `skill-admission.json` policy (absent -> `Ok(None)`).
pub fn load_skill_admission_policy() -> Result<Option<SkillAdmissionPolicy>, AdmissionError> {
    let path = default_skill_admission_policy_path()?;
    load_skill_admission_policy_with(&path, &SystemPolicyFs)
}

/// Loads and validates `skill-admission.json` through an injectable [`PolicyFs`].
pub fn load_skill_admission_policy_with(
    path: &Path,
    fs: &dyn PolicyFs,
) -> Result<Option<SkillAdmissionPolicy>, AdmissionError> {
    let Some(bytes) = fs.verify_and_read(path, MAX_POLICY_BYTES)? else {
        return Ok(None);
    };
    let raw = String::from_utf8(bytes)
        .map_err(|_| AdmissionError::InvalidPolicy("policy file is not valid UTF-8".into()))?;
    parse_skill_admission_policy(&raw).map(Some)
}

fn parse_trusted_keys(raw_keys: Vec<String>) -> Result<Vec<[u8; 32]>, AdmissionError> {
    let mut keys = Vec::with_capacity(raw_keys.len());
    for raw_key in raw_keys {
        let bytes = decode_fixed_hex::<32>(&raw_key, "trusted_provenance_key")
            .map_err(|e| AdmissionError::InvalidPolicy(e.to_string()))?;
        VerifyingKey::from_bytes(&bytes)
            .map_err(|_| AdmissionError::InvalidPolicy("invalid Ed25519 verifying key".into()))?;
        keys.push(bytes);
    }
    Ok(keys)
}

fn canonicalize_pins(
    raw_pins: Vec<SkillProvenancePin>,
) -> Result<Vec<SkillProvenancePin>, AdmissionError> {
    let mut pins = Vec::with_capacity(raw_pins.len());
    let mut seen = HashSet::new();
    for pin in raw_pins {
        let skill_id = canonicalize_skill_id(&pin.skill_id)?;
        if !seen.insert(skill_id.clone()) {
            return Err(AdmissionError::InvalidPolicy(format!(
                "duplicate pin for '{skill_id}'"
            )));
        }
        pins.push(SkillProvenancePin {
            skill_id,
            repo_url: pin
                .repo_url
                .as_deref()
                .map(canonicalize_repo_url)
                .transpose()?,
            commit_sha: pin
                .commit_sha
                .as_deref()
                .map(canonicalize_commit_sha)
                .transpose()?,
            subdir: pin.subdir.as_deref().map(canonicalize_subdir).transpose()?,
            content_sha256: canonicalize_sha256(&pin.content_sha256)?,
        });
    }
    Ok(pins)
}

fn canonicalize_revocations(
    raw_revs: Vec<SkillRevocation>,
) -> Result<Vec<SkillRevocation>, AdmissionError> {
    let mut revocations = Vec::with_capacity(raw_revs.len());
    for rev in raw_revs {
        let reason = rev.reason.trim().to_owned();
        if reason.is_empty() {
            return Err(AdmissionError::InvalidPolicy(
                "revocation requires reason".into(),
            ));
        }
        let skill_id = rev
            .skill_id
            .as_deref()
            .map(canonicalize_skill_id)
            .transpose()?;
        let content_sha256 = rev
            .content_sha256
            .as_deref()
            .map(canonicalize_sha256)
            .transpose()?;
        let repo_url = rev
            .repo_url
            .as_deref()
            .map(canonicalize_repo_url)
            .transpose()?;
        let commit_sha = rev
            .commit_sha
            .as_deref()
            .map(canonicalize_commit_sha)
            .transpose()?;
        if skill_id.is_none()
            && content_sha256.is_none()
            && repo_url.is_none()
            && commit_sha.is_none()
        {
            return Err(AdmissionError::InvalidPolicy(
                "revocation requires a match field".into(),
            ));
        }
        revocations.push(SkillRevocation {
            skill_id,
            content_sha256,
            repo_url,
            commit_sha,
            reason,
        });
    }
    Ok(revocations)
}

/// Parses and canonicalises a `skill-admission.json` document fail-closed.
pub fn parse_skill_admission_policy(raw: &str) -> Result<SkillAdmissionPolicy, AdmissionError> {
    serde_json::from_str::<NoDupJson>(raw)
        .map_err(|e| AdmissionError::InvalidPolicy(e.to_string()))?;
    let parsed: RawAdmissionPolicy =
        serde_json::from_str(raw).map_err(|e| AdmissionError::InvalidPolicy(e.to_string()))?;
    if parsed.schema_version != SKILL_ADMISSION_SCHEMA_VERSION {
        return Err(AdmissionError::InvalidPolicy(format!(
            "unsupported schema_version {}",
            parsed.schema_version
        )));
    }
    Ok(SkillAdmissionPolicy {
        schema_version: parsed.schema_version,
        require_pinned: parsed.require_pinned,
        trusted_provenance_keys: parse_trusted_keys(parsed.trusted_provenance_keys)?,
        pins: canonicalize_pins(parsed.pins)?,
        revocations: canonicalize_revocations(parsed.revocations)?,
        policy_sha256: sha256_hex(raw.as_bytes()),
    })
}

fn check_revocations(
    policy: &SkillAdmissionPolicy,
    skill_id: &str,
    content_sha: &str,
    provenance: Option<&VerifiedSkillProvenance>,
) -> Result<(), AdmissionError> {
    let repo_url = provenance.and_then(VerifiedSkillProvenance::repo_url);
    let commit_sha = provenance.and_then(VerifiedSkillProvenance::commit_sha);
    for rev in &policy.revocations {
        if rev.skill_id.as_deref() == Some(skill_id)
            || rev.content_sha256.as_deref() == Some(content_sha)
            || (repo_url.is_some() && rev.repo_url.as_deref() == repo_url)
            || (commit_sha.is_some() && rev.commit_sha.as_deref() == commit_sha)
        {
            return Err(AdmissionError::Revoked {
                reason: rev.reason.clone(),
            });
        }
    }
    for rev in &policy.revocations {
        if rev.repo_url.is_some() && repo_url.is_none() {
            return Err(AdmissionError::UnverifiableProvenance(
                "authenticated repo_url provenance required for repository revocation".into(),
            ));
        }
        if rev.commit_sha.is_some() && commit_sha.is_none() {
            return Err(AdmissionError::UnverifiableProvenance(
                "authenticated commit_sha provenance required for commit revocation".into(),
            ));
        }
    }
    Ok(())
}

fn verify_provenance_binding(
    policy: Option<&SkillAdmissionPolicy>,
    canon_id: &str,
    bundle: &VerifiedSkillBundle,
    provenance: Option<&VerifiedSkillProvenance>,
) -> Result<(), AdmissionError> {
    if let Some(prov) = provenance {
        if prov.skill_id() != canon_id || prov.content_sha256() != bundle.content_sha256() {
            return Err(AdmissionError::UnverifiableProvenance(
                "verified provenance does not match skill_id or bundle digest".into(),
            ));
        }
        if let Some(pol) = policy {
            if !pol
                .trusted_provenance_keys()
                .contains(prov.verified_by_key())
            {
                return Err(AdmissionError::UnverifiableProvenance(
                    "provenance verifying key is not trusted by active policy".into(),
                ));
            }
        }
    }
    Ok(())
}

fn match_pin(
    pin: &SkillProvenancePin,
    content_sha: &str,
    provenance: Option<&VerifiedSkillProvenance>,
) -> Result<(), AdmissionError> {
    let repo_url = provenance.and_then(VerifiedSkillProvenance::repo_url);
    let commit_sha = provenance.and_then(VerifiedSkillProvenance::commit_sha);
    let subdir = provenance.and_then(VerifiedSkillProvenance::subdir);
    if pin.content_sha256 != content_sha
        || (pin.repo_url.is_some() && pin.repo_url.as_deref() != repo_url)
        || (pin.commit_sha.is_some() && pin.commit_sha.as_deref() != commit_sha)
        || (pin.subdir.is_some() && pin.subdir.as_deref() != subdir)
    {
        return Err(AdmissionError::PinMismatch(format!(
            "provenance or content digest mismatch for '{}'",
            pin.skill_id
        )));
    }
    Ok(())
}

/// Evaluates skill admission fail-closed using authenticated provenance. Revocations ALWAYS override pins.
pub fn evaluate_admission(
    policy: Option<&SkillAdmissionPolicy>,
    skill_id: &str,
    provenance: Option<&VerifiedSkillProvenance>,
    bundle: &VerifiedSkillBundle,
) -> Result<AdmissionDecision, AdmissionError> {
    let canon_id = canonicalize_skill_id(skill_id)?;
    verify_provenance_binding(policy, &canon_id, bundle, provenance)?;
    let Some(policy) = policy else {
        return Ok(AdmissionDecision::AllowedNoPolicy);
    };
    check_revocations(policy, &canon_id, bundle.content_sha256(), provenance)?;
    if let Some(pin) = policy.pins.iter().find(|p| p.skill_id == canon_id) {
        match_pin(pin, bundle.content_sha256(), provenance)?;
        return Ok(AdmissionDecision::AllowedPinned);
    }
    if policy.require_pinned {
        return Err(AdmissionError::UnpinnedSkill(canon_id));
    }
    Ok(AdmissionDecision::AllowedUnpinned)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    skill_id: String,
    content_sha256: String,
    repo_url: Option<String>,
    commit_sha: Option<String>,
    subdir: Option<String>,
    verified_by_key: Option<[u8; 32]>,
}

/// Bounded policy- and provenance-keyed admission cache that always re-checks revocations.
#[derive(Debug, Default)]
pub struct AdmissionCache {
    policy_sha256: Option<String>,
    entries: HashMap<CacheKey, AdmissionDecision>,
}

impl AdmissionCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates admission, keying by full authenticated provenance and unconditionally checking revocations.
    pub fn evaluate_cached(
        &mut self,
        policy: Option<&SkillAdmissionPolicy>,
        skill_id: &str,
        provenance: Option<&VerifiedSkillProvenance>,
        bundle: &VerifiedSkillBundle,
    ) -> Result<AdmissionDecision, AdmissionError> {
        let current_fp = policy.map(|p| p.policy_sha256.clone());
        if self.policy_sha256 != current_fp {
            self.entries.clear();
            self.policy_sha256 = current_fp;
        }
        let canon_id = canonicalize_skill_id(skill_id)?;
        verify_provenance_binding(policy, &canon_id, bundle, provenance)?;
        if let Some(pol) = policy {
            check_revocations(pol, &canon_id, bundle.content_sha256(), provenance)?;
        }
        let key = CacheKey {
            skill_id: canon_id,
            content_sha256: bundle.content_sha256().to_owned(),
            repo_url: provenance
                .and_then(VerifiedSkillProvenance::repo_url)
                .map(str::to_owned),
            commit_sha: provenance
                .and_then(VerifiedSkillProvenance::commit_sha)
                .map(str::to_owned),
            subdir: provenance
                .and_then(VerifiedSkillProvenance::subdir)
                .map(str::to_owned),
            verified_by_key: provenance.map(|p| *p.verified_by_key()),
        };
        if let Some(&decision) = self.entries.get(&key) {
            return Ok(decision);
        }
        let decision = evaluate_admission(policy, skill_id, provenance, bundle)?;
        if self.entries.len() >= MAX_ADMISSION_CACHE_ENTRIES {
            self.entries.clear();
        }
        self.entries.insert(key, decision);
        Ok(decision)
    }
}
