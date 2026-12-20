use serde_json::json;

use super::*;

pub(super) const OPENAI_URL: &str = "https://api.openai.com/v1";
pub(super) const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
pub(super) const COMMAND_CODE_URL: &str = "https://api.commandcode.ai/v1";
pub(super) const OLLAMA_URL: &str = "http://127.0.0.1:11434/v1";

pub(super) fn sample_candidate(
    requested: &str,
    runtime: &str,
    base_url: Option<&str>,
    model: &str,
    caps: RouteCapabilities,
) -> RouteCandidate {
    RouteCandidate {
        requested_provider: requested.into(),
        runtime_provider: runtime.into(),
        base_url: base_url.map(str::to_owned),
        model: model.into(),
        classification: RouteClassification {
            protocol: ProtocolFamily::ChatCompletions,
            auth: AuthFamily::ApiKey,
        },
        capabilities: caps,
        extra_body: None,
    }
}

pub(super) fn full_verified_caps(is_free: bool) -> RouteCapabilities {
    RouteCapabilities {
        tools: Some(true),
        images: Some(true),
        reasoning: Some(true),
        structured_output: Some(true),
        is_free: Some(is_free),
        verified: true,
    }
}

pub(super) fn openai_cand(base_url: &str) -> RouteCandidate {
    sample_candidate(
        "openai",
        "openai",
        Some(base_url),
        "gpt-6",
        full_verified_caps(false),
    )
}

pub(super) fn openrouter_cand(model: &str) -> RouteCandidate {
    sample_candidate(
        "openrouter",
        "openrouter",
        Some(OPENROUTER_URL),
        model,
        full_verified_caps(false),
    )
}

pub(super) fn command_code_cand(model: &str) -> RouteCandidate {
    sample_candidate(
        "command-code",
        "command-code",
        Some(COMMAND_CODE_URL),
        model,
        full_verified_caps(false),
    )
}

pub(super) fn ollama_cand(base_url: &str) -> RouteCandidate {
    sample_candidate(
        "ollama",
        "ollama",
        Some(base_url),
        "qwen3",
        full_verified_caps(true),
    )
}

#[test]
fn capability_match_never_authorizes_zdr_blocked_routes() {
    let candidates = [
        openai_cand(OPENAI_URL),
        openrouter_cand("google/gemini-4"),
        ollama_cand(OLLAMA_URL),
    ];
    let res = authorize_and_filter_candidates(
        &candidates,
        ZdrPolicy::Require,
        CloudEscalationPolicy::Allow,
        RequiredCapabilities {
            tools: true,
            reasoning: true,
            require_verified: true,
            ..Default::default()
        },
        &ProviderRoutingPolicy::default(),
    )
    .expect("openrouter satisfies ZDR");
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].candidate().runtime_provider, "openrouter");
    assert_eq!(res[0].zdr_adapter(), Some(ZdrAdapter::OpenRouter));
    assert_eq!(
        res[0].locked_extra_body().unwrap()["provider"]["zdr"],
        json!(true)
    );
}

#[test]
fn capability_match_never_authorizes_cloud_blocked_routes() {
    let candidates = [
        openai_cand(OPENAI_URL),
        openrouter_cand("google/gemini-4"),
        ollama_cand(OLLAMA_URL),
    ];
    let local_only = authorize_and_filter_candidates(
        &candidates,
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Never,
        RequiredCapabilities::default(),
        &ProviderRoutingPolicy::default(),
    )
    .expect("loopback ollama allowed");
    assert_eq!(local_only.len(), 1);
    assert_eq!(local_only[0].candidate().runtime_provider, "ollama");
}

#[test]
fn require_verified_rejects_unverified_even_without_feature_flags() {
    let unverified_free = sample_candidate(
        "openrouter",
        "openrouter",
        Some(OPENROUTER_URL),
        "openrouter/google/gemini-4.0",
        RouteCapabilities {
            tools: None,
            images: Some(true),
            reasoning: Some(true),
            structured_output: Some(false),
            is_free: Some(true),
            verified: false,
        },
    );
    let free_policy = ProviderRoutingPolicy {
        default_rule: RoutingRule {
            free_only: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let err = authorize_and_filter_candidates(
        std::slice::from_ref(&unverified_free),
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Allow,
        RequiredCapabilities {
            require_verified: true,
            ..Default::default()
        },
        &free_policy,
    )
    .unwrap_err();
    assert!(matches!(err, RoutingPolicyError::NoEligibleRoute { .. }));
    assert!(err.to_string().contains("no authorised route matched"));
}

#[test]
fn required_capabilities_checks_explicit_false_and_unknown_fields() {
    let partial = RouteCapabilities {
        tools: Some(false),
        images: None,
        reasoning: Some(true),
        structured_output: Some(true),
        is_free: Some(false),
        verified: true,
    };
    let need_tools = RequiredCapabilities {
        tools: true,
        ..Default::default()
    };
    assert!(!need_tools.matches(&partial));
    let need_verified_images = RequiredCapabilities {
        images: true,
        require_verified: true,
        ..Default::default()
    };
    assert!(!need_verified_images.matches(&partial));
    let need_unverified_images = RequiredCapabilities {
        images: true,
        require_verified: false,
        ..Default::default()
    };
    assert!(need_unverified_images.matches(&partial));
}

#[test]
fn routing_rules_enforce_only_ignore_and_free_only() {
    let openai = [openai_cand(OPENAI_URL)];
    let cases = [
        (
            RoutingRule {
                only: vec!["openrouter".into()],
                ..Default::default()
            },
            "routing_policy.only",
        ),
        (
            RoutingRule {
                ignore: vec!["openai".into()],
                ..Default::default()
            },
            "routing_policy.ignore",
        ),
        (
            RoutingRule {
                free_only: true,
                ..Default::default()
            },
            "free_only",
        ),
    ];
    for (default_rule, expected) in cases {
        let policy = ProviderRoutingPolicy {
            default_rule,
            ..Default::default()
        };
        let err = authorize_and_filter_candidates(
            &openai,
            ZdrPolicy::Allow,
            CloudEscalationPolicy::Allow,
            RequiredCapabilities::default(),
            &policy,
        )
        .unwrap_err();
        assert!(err.to_string().contains(expected));
    }
}

#[test]
fn rejects_disallowed_zdr_extra_body_plugins() {
    let mut bad_zdr = openrouter_cand("google/gemini-4");
    bad_zdr.extra_body = Some(json!({"plugins": ["web"]}));
    let err = authorize_and_filter_candidates(
        &[bad_zdr],
        ZdrPolicy::Require,
        CloudEscalationPolicy::Allow,
        RequiredCapabilities::default(),
        &ProviderRoutingPolicy::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("plugins"));
}

#[test]
fn exact_model_override_key_precedes_normalized_alias() {
    let mut policy = ProviderRoutingPolicy::default();
    policy.model_overrides.insert(
        "m-1".into(),
        RoutingRule {
            ignore: vec!["openai".into()],
            ..Default::default()
        },
    );
    policy.model_overrides.insert(
        "m.1".into(),
        RoutingRule {
            ignore: vec!["openrouter".into()],
            ..Default::default()
        },
    );

    let mut dot_oa = openai_cand(OPENAI_URL);
    dot_oa.model = "m.1".into();
    let dot_or = openrouter_cand("m.1");
    let dot_res = authorize_and_filter_candidates(
        &[dot_oa, dot_or],
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Allow,
        RequiredCapabilities::default(),
        &policy,
    )
    .expect("m.1 keeps openai");
    assert_eq!(dot_res.len(), 1);
    assert_eq!(dot_res[0].candidate().requested_provider, "openai");

    let mut dash_oa = openai_cand(OPENAI_URL);
    dash_oa.model = "m-1".into();
    let dash_or = openrouter_cand("m-1");
    let dash_res = authorize_and_filter_candidates(
        &[dash_oa, dash_or],
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Allow,
        RequiredCapabilities::default(),
        &policy,
    )
    .expect("m-1 keeps openrouter");
    assert_eq!(dash_res.len(), 1);
    assert_eq!(dash_res[0].candidate().requested_provider, "openrouter");
}

fn mixed_model_override_policy() -> ProviderRoutingPolicy {
    let mut policy = ProviderRoutingPolicy::default();
    policy.model_overrides.insert(
        "google/gemini-4-0".into(),
        RoutingRule {
            only: vec!["openrouter".into(), "command-code".into()],
            ignore: vec!["openai".into()],
            order: vec!["command-code".into(), "openrouter".into()],
            free_only: false,
        },
    );
    policy.model_overrides.insert(
        "anthropic/claude-4".into(),
        RoutingRule {
            order: vec!["openrouter".into(), "command-code".into()],
            ..Default::default()
        },
    );
    policy
}

#[test]
fn mixed_model_candidates_sort_by_per_model_override_rules() {
    let mut gem_or_alias = openrouter_cand("openrouter/google/gemini-4.0");
    gem_or_alias.requested_provider = "or-alias".into();
    let candidates = [
        ollama_cand(OLLAMA_URL),
        command_code_cand("anthropic/claude-4"),
        gem_or_alias,
        command_code_cand("openrouter/google/gemini-4.0"),
        openrouter_cand("anthropic/claude-4"),
    ];
    let required = RequiredCapabilities {
        tools: true,
        images: true,
        reasoning: true,
        structured_output: true,
        require_verified: true,
    };
    let ordered = authorize_and_filter_candidates(
        &candidates,
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Allow,
        required,
        &mixed_model_override_policy(),
    )
    .expect("mixed models sorted by per-model rule");
    let pairs: Vec<_> = ordered
        .iter()
        .map(|r| {
            (
                r.candidate().runtime_provider.as_str(),
                r.candidate().model.as_str(),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("command-code", "openrouter/google/gemini-4.0"),
            ("openrouter", "anthropic/claude-4"),
            ("command-code", "anthropic/claude-4"),
            ("openrouter", "openrouter/google/gemini-4.0"),
            ("ollama", "qwen3"),
        ]
    );
}

#[test]
fn normalize_model_override_key_strips_openrouter_prefix_and_dots() {
    assert_eq!(
        normalize_model_override_key("openrouter/google/gemini-4.0"),
        "google/gemini-4-0"
    );
}
