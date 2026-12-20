//! Cryptographically authenticated skill provenance attestations (Ed25519).
//!
//! `VerifiedSkillProvenance` has strictly private fields and can ONLY be constructed
//! by verifying an Ed25519 signature under an OS-trusted policy verifying key against
//! the domain-separated canonical tuple `(skill_id, repo_url, commit_sha, subdir, content_sha256)`
//! AND confirming `content_sha256 == bundle.content_sha256()`.

use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

use super::canon::{
    canonicalize_commit_sha, canonicalize_repo_url, canonicalize_sha256, canonicalize_skill_id,
    canonicalize_subdir, decode_fixed_hex,
};
use super::{AdmissionError, VerifiedSkillBundle};

const ATTESTATION_DOMAIN: &[u8] = b"hermes-skill-provenance-v1\0";

/// Serialisable signed provenance attestation supplied alongside a skill bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillProvenanceAttestation {
    pub skill_id: String,
    #[serde(default)]
    pub repo_url: Option<String>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub subdir: Option<String>,
    pub content_sha256: String,
    pub signature_hex: String,
}

/// Authenticated, immutable provenance cryptographically bound to a [`VerifiedSkillBundle`]
/// and the exact OS-trusted verifying key that authenticated it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSkillProvenance {
    skill_id: String,
    repo_url: Option<String>,
    commit_sha: Option<String>,
    subdir: Option<String>,
    content_sha256: String,
    verified_by_key: [u8; 32],
}

impl VerifiedSkillProvenance {
    #[must_use]
    pub fn skill_id(&self) -> &str {
        &self.skill_id
    }

    #[must_use]
    pub fn repo_url(&self) -> Option<&str> {
        self.repo_url.as_deref()
    }

    #[must_use]
    pub fn commit_sha(&self) -> Option<&str> {
        self.commit_sha.as_deref()
    }

    #[must_use]
    pub fn subdir(&self) -> Option<&str> {
        self.subdir.as_deref()
    }

    #[must_use]
    pub fn content_sha256(&self) -> &str {
        &self.content_sha256
    }

    #[must_use]
    pub fn verified_by_key(&self) -> &[u8; 32] {
        &self.verified_by_key
    }

    /// Verifies `attestation` against `bundle` and the active OS-trusted [`SkillAdmissionPolicy`].
    pub fn verify(
        attestation: &SkillProvenanceAttestation,
        bundle: &VerifiedSkillBundle,
        policy: &super::SkillAdmissionPolicy,
    ) -> Result<Self, AdmissionError> {
        let trusted_verifying_keys = policy.trusted_provenance_keys();
        if trusted_verifying_keys.is_empty() {
            return Err(AdmissionError::UnverifiableProvenance(
                "no trusted_provenance_keys configured in admission policy".into(),
            ));
        }
        let skill_id = canonicalize_skill_id(&attestation.skill_id)?;
        let repo_url = attestation
            .repo_url
            .as_deref()
            .map(canonicalize_repo_url)
            .transpose()?;
        let commit_sha = attestation
            .commit_sha
            .as_deref()
            .map(canonicalize_commit_sha)
            .transpose()?;
        let subdir = attestation
            .subdir
            .as_deref()
            .map(canonicalize_subdir)
            .transpose()?;
        let content_sha256 = canonicalize_sha256(&attestation.content_sha256)?;
        if content_sha256 != bundle.content_sha256() {
            return Err(AdmissionError::UnverifiableProvenance(
                "attestation content_sha256 does not match verified bundle digest".into(),
            ));
        }

        let sig_bytes = decode_fixed_hex::<64>(&attestation.signature_hex, "signature_hex")?;
        let signature = Signature::from_bytes(&sig_bytes);
        let payload = canonical_attestation_payload(
            &skill_id,
            repo_url.as_deref(),
            commit_sha.as_deref(),
            subdir.as_deref(),
            &content_sha256,
        );

        let matched_key = trusted_verifying_keys
            .iter()
            .find(|key_bytes| {
                VerifyingKey::from_bytes(key_bytes)
                    .map(|vk| vk.verify_strict(&payload, &signature).is_ok())
                    .unwrap_or(false)
            })
            .copied()
            .ok_or_else(|| {
                AdmissionError::UnverifiableProvenance(
                    "provenance attestation signature failed verification against trusted keys"
                        .into(),
                )
            })?;
        Ok(Self {
            skill_id,
            repo_url,
            commit_sha,
            subdir,
            content_sha256,
            verified_by_key: matched_key,
        })
    }
}

pub(super) fn canonical_attestation_payload(
    skill_id: &str,
    repo_url: Option<&str>,
    commit_sha: Option<&str>,
    subdir: Option<&str>,
    content_sha256: &str,
) -> Vec<u8> {
    let mut out = Vec::from(ATTESTATION_DOMAIN);
    append_field(&mut out, Some(skill_id));
    append_field(&mut out, repo_url);
    append_field(&mut out, commit_sha);
    append_field(&mut out, subdir);
    append_field(&mut out, Some(content_sha256));
    out
}

fn append_field(out: &mut Vec<u8>, value: Option<&str>) {
    match value {
        Some(s) => {
            out.push(1);
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        None => out.push(0),
    }
}

/// Signs a canonical [`SkillProvenanceAttestation`] using an Ed25519 signing key.
pub fn sign_provenance_attestation(
    signing_key: &ed25519_dalek::SigningKey,
    skill_id: &str,
    repo_url: Option<&str>,
    commit_sha: Option<&str>,
    subdir: Option<&str>,
    content_sha256: &str,
) -> Result<SkillProvenanceAttestation, AdmissionError> {
    use ed25519_dalek::Signer;

    let skill_id = canonicalize_skill_id(skill_id)?;
    let repo_url = repo_url.map(canonicalize_repo_url).transpose()?;
    let commit_sha = commit_sha.map(canonicalize_commit_sha).transpose()?;
    let subdir = subdir.map(canonicalize_subdir).transpose()?;
    let content_sha256 = canonicalize_sha256(content_sha256)?;
    let payload = canonical_attestation_payload(
        &skill_id,
        repo_url.as_deref(),
        commit_sha.as_deref(),
        subdir.as_deref(),
        &content_sha256,
    );
    let sig = signing_key.sign(&payload);
    let signature_hex: String = sig.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
    Ok(SkillProvenanceAttestation {
        skill_id,
        repo_url,
        commit_sha,
        subdir,
        content_sha256,
        signature_hex,
    })
}
