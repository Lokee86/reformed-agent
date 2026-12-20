use std::collections::BTreeSet;

use super::*;

#[test]
fn canonical_ids_and_aliases_are_globally_unique() {
    let mut seen = BTreeSet::new();
    for e in MODEL_CAPABILITIES {
        assert!(
            seen.insert(e.canonical_id.to_ascii_lowercase()),
            "duplicate canonical id: {}",
            e.canonical_id
        );
        for alias in e.aliases {
            assert!(
                seen.insert(alias.to_ascii_lowercase()),
                "duplicate alias: {alias}"
            );
        }
    }
    assert_ne!(
        lookup_model_capability("gpt-5-mini")
            .expect("gpt-5-mini")
            .canonical_id,
        lookup_model_capability("gpt-5.4-mini")
            .expect("gpt-5.4-mini")
            .canonical_id
    );
}

#[test]
fn rejects_unknown_nested_and_conflicting_provider_prefixes() {
    assert_eq!(lookup_model_capability(""), None);
    assert_eq!(lookup_model_capability("invalid/gpt-5.4"), None);
    assert_eq!(lookup_model_capability("anthropic/gpt-5.4"), None);
    assert_eq!(lookup_model_capability("openai/nested/gpt-5.4"), None);
    assert!(!is_model_available_on_provider("invalid/gpt-5.4", "openai"));
    assert!(!is_model_available_on_provider(
        "anthropic/gpt-5.4",
        "openai"
    ));
    assert!(!is_model_available_on_provider(
        "openai/nested/gpt-5.4",
        "openai"
    ));
    assert!(is_model_available_on_provider("openai/gpt-5.4", "openai"));
    assert!(is_model_available_on_provider(
        "claude-opus-4.6",
        "anthropic"
    ));
    assert!(!is_model_available_on_provider("unknown-model", "openai"));

    assert!(matches!(
        validate_reasoning_effort("invalid/gpt-5.4", "openai", "high", true),
        Err(ReasoningEffortError::MalformedModelId { .. })
    ));
    assert!(matches!(
        validate_reasoning_effort("anthropic/gpt-5.4", "openai", "high", true),
        Err(ReasoningEffortError::ConflictingProviderPrefix { .. })
    ));
}

#[test]
fn enforces_provider_specific_reasoning_scales_and_verification_modes() {
    // Bedrock supports "max" on Claude 4.6, OpenRouter supports "xhigh" on GPT-5.4,
    // and per-provider capability slices enforce distinct reasoning scales where they differ.
    let ok_anth = validate_reasoning_effort("anthropic/claude-opus-4.6", "anthropic", "max", true)
        .expect("anthropic supports max");
    assert_eq!(ok_anth.entry.canonical_id, "claude-opus-4-6");
    assert!(ok_anth.verified);
    assert!(validate_reasoning_effort("claude-opus-4-6", "bedrock", "max", true).is_ok());
    assert!(validate_reasoning_effort("gpt-5.4", "openrouter", "xhigh", true).is_ok());

    assert!(validate_reasoning_effort("qwen3-235b", "ollama", "on", false).is_ok());
    let err_ollama = validate_reasoning_effort("qwen3-235b", "ollama", "xhigh", false)
        .expect_err("ollama qwen slice rejects xhigh");
    assert!(matches!(
        err_ollama,
        ReasoningEffortError::UnsupportedEffort { .. }
    ));

    // Unverified model: rejected under strict mode, marked verified=false under advisory mode.
    let strict_err = validate_reasoning_effort("qwen3-235b", "qwen", "on", true)
        .expect_err("strict rejects unverified");
    assert!(matches!(
        strict_err,
        ReasoningEffortError::UnverifiedMetadata { .. }
    ));
    let adv_ok = validate_reasoning_effort("qwen3-235b", "qwen", "on", false)
        .expect("advisory allows unverified");
    assert!(!adv_ok.verified);

    let unknown =
        validate_reasoning_effort("no-such-model", "openai", "high", true).expect_err("unknown");
    let unavail =
        validate_reasoning_effort("gpt-5.4", "anthropic", "high", true).expect_err("unavailable");

    for err in [
        ReasoningEffortError::MalformedModelId {
            model: "bad/x".into(),
        },
        ReasoningEffortError::ConflictingProviderPrefix {
            model: "anthropic/gpt-5.4".into(),
            prefix: "anthropic".into(),
            provider: "openai".into(),
        },
        unknown,
        unavail,
        err_ollama,
        strict_err,
    ] {
        assert!(!err.to_string().is_empty());
    }
}
