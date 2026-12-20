//! Authoritative shared model-capability and provider-specific reasoning registry (`V1-2`).
//!
//! Distinguishes canonical model identifiers and aliases, provider availability,
//! context and output limits, per-provider `reasoning_efforts`, modalities,
//! tool capabilities and verified versus unverified metadata. Presence in this
//! registry never implies availability on every provider.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Whether a catalog entry's limits and capabilities have been verified directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataStatus {
    Verified,
    Unverified,
}

/// Input modality supported by a model entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Pdf,
}

/// Provider-specific availability and supported reasoning scale for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCapability {
    pub provider: &'static str,
    pub reasoning_efforts: &'static [&'static str],
}

/// Authoritative capability record for one model family/identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelCapabilityEntry {
    pub canonical_id: &'static str,
    pub aliases: &'static [&'static str],
    pub provider_capabilities: &'static [ProviderCapability],
    pub context_window_tokens: u64,
    pub max_output_tokens: u64,
    pub modalities: &'static [Modality],
    pub supports_tools: bool,
    pub metadata_status: MetadataStatus,
}

impl ModelCapabilityEntry {
    /// Returns the provider-specific capability record for `provider`, if available.
    #[must_use]
    pub fn provider_capability(&self, provider: &str) -> Option<&'static ProviderCapability> {
        let p = provider.trim();
        self.provider_capabilities
            .iter()
            .find(|pc| pc.provider.eq_ignore_ascii_case(p))
    }

    /// Returns the list of provider names where this model is available.
    #[must_use]
    pub fn available_provider_names(&self) -> Vec<&'static str> {
        self.provider_capabilities
            .iter()
            .map(|pc| pc.provider)
            .collect()
    }
}

/// Result of validating a provider-specific reasoning effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasoningValidation {
    pub entry: &'static ModelCapabilityEntry,
    pub verified: bool,
}

/// Validation error when checking provider-specific `reasoning_efforts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReasoningEffortError {
    MalformedModelId {
        model: String,
    },
    ConflictingProviderPrefix {
        model: String,
        prefix: String,
        provider: String,
    },
    UnknownModel {
        model: String,
    },
    UnavailableOnProvider {
        model: String,
        provider: String,
        available_providers: Vec<&'static str>,
    },
    UnsupportedEffort {
        model: String,
        provider: String,
        effort: String,
        supported: &'static [&'static str],
    },
    UnverifiedMetadata {
        model: String,
    },
}

impl fmt::Display for ReasoningEffortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedModelId { model } => {
                write!(f, "model identifier '{model}' has an invalid provider prefix")
            }
            Self::ConflictingProviderPrefix {
                model,
                prefix,
                provider,
            } => write!(
                f,
                "model '{model}' carries provider prefix '{prefix}' conflicting with provider '{provider}'"
            ),
            Self::UnknownModel { model } => {
                write!(f, "model '{model}' is not in the capability registry")
            }
            Self::UnavailableOnProvider {
                model,
                provider,
                available_providers,
            } => write!(
                f,
                "model '{model}' is not available on provider '{provider}' (available on: {})",
                available_providers.join(", ")
            ),
            Self::UnsupportedEffort {
                model,
                provider,
                effort,
                supported,
            } => write!(
                f,
                "reasoning effort '{effort}' is not supported by '{model}' on '{provider}' (supported: {})",
                supported.join(", ")
            ),
            Self::UnverifiedMetadata { model } => {
                write!(f, "model '{model}' metadata is unverified and rejected under strict mode")
            }
        }
    }
}

impl std::error::Error for ReasoningEffortError {}

const KNOWN_PROVIDERS: &[&str] = &[
    "openai",
    "openai-codex",
    "anthropic",
    "bedrock",
    "vertex",
    "gemini",
    "openrouter",
    "qwen",
    "ollama",
    "vllm",
];

const GPT_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh"];
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "max"];
const GEMINI_EFFORTS: &[&str] = &["minimal", "low", "medium", "high"];
const QWEN_EFFORTS: &[&str] = &["off", "on"];
const TEXT_ONLY: &[Modality] = &[Modality::Text];
const TEXT_IMAGE: &[Modality] = &[Modality::Text, Modality::Image];
const TEXT_IMAGE_PDF: &[Modality] = &[Modality::Text, Modality::Image, Modality::Pdf];
const TEXT_IMAGE_AUDIO_PDF: &[Modality] = &[
    Modality::Text,
    Modality::Image,
    Modality::Audio,
    Modality::Pdf,
];

const GPT_PROVIDERS: &[ProviderCapability] = &[
    ProviderCapability {
        provider: "openai",
        reasoning_efforts: GPT_EFFORTS,
    },
    ProviderCapability {
        provider: "openai-codex",
        reasoning_efforts: GPT_EFFORTS,
    },
    ProviderCapability {
        provider: "openrouter",
        reasoning_efforts: GPT_EFFORTS,
    },
];

const CLAUDE_PROVIDERS: &[ProviderCapability] = &[
    ProviderCapability {
        provider: "anthropic",
        reasoning_efforts: CLAUDE_EFFORTS,
    },
    ProviderCapability {
        provider: "bedrock",
        reasoning_efforts: CLAUDE_EFFORTS,
    },
    ProviderCapability {
        provider: "vertex",
        reasoning_efforts: CLAUDE_EFFORTS,
    },
    ProviderCapability {
        provider: "openrouter",
        reasoning_efforts: CLAUDE_EFFORTS,
    },
];

const GEMINI_PROVIDERS: &[ProviderCapability] = &[
    ProviderCapability {
        provider: "gemini",
        reasoning_efforts: GEMINI_EFFORTS,
    },
    ProviderCapability {
        provider: "vertex",
        reasoning_efforts: GEMINI_EFFORTS,
    },
    ProviderCapability {
        provider: "openrouter",
        reasoning_efforts: GEMINI_EFFORTS,
    },
];

const QWEN_PROVIDERS: &[ProviderCapability] = &[
    ProviderCapability {
        provider: "qwen",
        reasoning_efforts: QWEN_EFFORTS,
    },
    ProviderCapability {
        provider: "openrouter",
        reasoning_efforts: QWEN_EFFORTS,
    },
    ProviderCapability {
        provider: "ollama",
        reasoning_efforts: QWEN_EFFORTS,
    },
    ProviderCapability {
        provider: "vllm",
        reasoning_efforts: QWEN_EFFORTS,
    },
];

/// Shared capability registry across provider routing, config validation, CLI and desktop.
pub const MODEL_CAPABILITIES: &[ModelCapabilityEntry] = &[
    ModelCapabilityEntry {
        canonical_id: "gpt-5.4",
        aliases: &["gpt-5.4-latest"],
        provider_capabilities: GPT_PROVIDERS,
        context_window_tokens: 400_000,
        max_output_tokens: 128_000,
        modalities: TEXT_IMAGE_PDF,
        supports_tools: true,
        metadata_status: MetadataStatus::Verified,
    },
    ModelCapabilityEntry {
        canonical_id: "gpt-5.4-mini",
        aliases: &["gpt-5.4-mini-latest"],
        provider_capabilities: GPT_PROVIDERS,
        context_window_tokens: 400_000,
        max_output_tokens: 128_000,
        modalities: TEXT_IMAGE,
        supports_tools: true,
        metadata_status: MetadataStatus::Verified,
    },
    ModelCapabilityEntry {
        canonical_id: "gpt-5-mini",
        aliases: &[],
        provider_capabilities: GPT_PROVIDERS,
        context_window_tokens: 400_000,
        max_output_tokens: 128_000,
        modalities: TEXT_IMAGE,
        supports_tools: true,
        metadata_status: MetadataStatus::Unverified,
    },
    ModelCapabilityEntry {
        canonical_id: "claude-opus-4-6",
        aliases: &["claude-opus-4.6"],
        provider_capabilities: CLAUDE_PROVIDERS,
        context_window_tokens: 1_000_000,
        max_output_tokens: 128_000,
        modalities: TEXT_IMAGE_PDF,
        supports_tools: true,
        metadata_status: MetadataStatus::Verified,
    },
    ModelCapabilityEntry {
        canonical_id: "claude-sonnet-4-6",
        aliases: &["claude-sonnet-4.6"],
        provider_capabilities: CLAUDE_PROVIDERS,
        context_window_tokens: 1_000_000,
        max_output_tokens: 64_000,
        modalities: TEXT_IMAGE_PDF,
        supports_tools: true,
        metadata_status: MetadataStatus::Verified,
    },
    ModelCapabilityEntry {
        canonical_id: "gemini-2.5-pro",
        aliases: &["gemini-2.5-pro-latest"],
        provider_capabilities: GEMINI_PROVIDERS,
        context_window_tokens: 1_048_576,
        max_output_tokens: 65_536,
        modalities: TEXT_IMAGE_AUDIO_PDF,
        supports_tools: true,
        metadata_status: MetadataStatus::Verified,
    },
    ModelCapabilityEntry {
        canonical_id: "qwen3-235b-a22b",
        aliases: &["qwen3-235b"],
        provider_capabilities: QWEN_PROVIDERS,
        context_window_tokens: 131_072,
        max_output_tokens: 32_768,
        modalities: TEXT_ONLY,
        supports_tools: true,
        metadata_status: MetadataStatus::Unverified,
    },
];

/// Parses an optional single `<known_provider>/<model>` prefix strictly.
/// Rejects empty parts, nested slashes or unknown provider prefixes.
fn parse_qualified_model_id(raw: &str) -> Result<(Option<&str>, &str), ReasoningEffortError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ReasoningEffortError::MalformedModelId {
            model: raw.to_string(),
        });
    }
    match trimmed.split_once('/') {
        None => Ok((None, trimmed)),
        Some((prefix, rest)) => {
            if prefix.is_empty()
                || rest.is_empty()
                || rest.contains('/')
                || !KNOWN_PROVIDERS
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(prefix))
            {
                return Err(ReasoningEffortError::MalformedModelId {
                    model: trimmed.to_string(),
                });
            }
            Ok((Some(prefix), rest))
        }
    }
}

fn find_model(key: &str) -> Option<&'static ModelCapabilityEntry> {
    MODEL_CAPABILITIES.iter().find(|e| {
        e.canonical_id.eq_ignore_ascii_case(key)
            || e.aliases.iter().any(|a| a.eq_ignore_ascii_case(key))
    })
}

/// Looks up a model entry by canonical identifier, alias or valid `<known_provider>/<id>`.
/// When a `<known_provider>/` prefix is present, rejects identifiers whose provider does not offer the model.
#[must_use]
pub fn lookup_model_capability(model_id_or_alias: &str) -> Option<&'static ModelCapabilityEntry> {
    let (prefix, key) = parse_qualified_model_id(model_id_or_alias).ok()?;
    let entry = find_model(key)?;
    if let Some(pref) = prefix {
        entry.provider_capability(pref)?;
    }
    Some(entry)
}

/// Returns whether `model_id_or_alias` is explicitly available on `provider`.
/// Rejects unknown, nested or conflicting provider prefixes.
#[must_use]
pub fn is_model_available_on_provider(model_id_or_alias: &str, provider: &str) -> bool {
    let prov = provider.trim();
    let Ok((prefix, key)) = parse_qualified_model_id(model_id_or_alias) else {
        return false;
    };
    if let Some(pref) = prefix {
        if !pref.eq_ignore_ascii_case(prov) {
            return false;
        }
    }
    find_model(key).is_some_and(|e| e.provider_capability(prov).is_some())
}

/// Validates `effort` against the model's provider-specific supported reasoning scale.
/// When `require_verified` is `true`, unverified entries fail closed with `UnverifiedMetadata`.
pub fn validate_reasoning_effort(
    model_id_or_alias: &str,
    provider: &str,
    effort: &str,
    require_verified: bool,
) -> Result<ReasoningValidation, ReasoningEffortError> {
    let prov = provider.trim();
    let (prefix, key) = parse_qualified_model_id(model_id_or_alias)?;
    if let Some(pref) = prefix {
        if !pref.eq_ignore_ascii_case(prov) {
            return Err(ReasoningEffortError::ConflictingProviderPrefix {
                model: model_id_or_alias.trim().to_string(),
                prefix: pref.to_string(),
                provider: prov.to_string(),
            });
        }
    }
    let entry = find_model(key).ok_or_else(|| ReasoningEffortError::UnknownModel {
        model: model_id_or_alias.trim().to_string(),
    })?;
    if require_verified && entry.metadata_status == MetadataStatus::Unverified {
        return Err(ReasoningEffortError::UnverifiedMetadata {
            model: entry.canonical_id.to_string(),
        });
    }
    let pc = entry.provider_capability(prov).ok_or_else(|| {
        ReasoningEffortError::UnavailableOnProvider {
            model: entry.canonical_id.to_string(),
            provider: prov.to_string(),
            available_providers: entry.available_provider_names(),
        }
    })?;
    let eff = effort.trim();
    if !pc
        .reasoning_efforts
        .iter()
        .any(|s| s.eq_ignore_ascii_case(eff))
    {
        return Err(ReasoningEffortError::UnsupportedEffort {
            model: entry.canonical_id.to_string(),
            provider: prov.to_string(),
            effort: eff.to_string(),
            supported: pc.reasoning_efforts,
        });
    }
    Ok(ReasoningValidation {
        entry,
        verified: entry.metadata_status == MetadataStatus::Verified,
    })
}

#[cfg(test)]
#[path = "model_capabilities_tests.rs"]
mod tests;
