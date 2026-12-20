//! Capability-checked provider routing policy composed strictly downstream of
//! [`ZdrPolicy`] and [`CloudEscalationPolicy`].
//!
//! Capability matches and user routing rules can NEVER authorise an endpoint
//! that [`validate_zdr_provider`] or [`validate_cloud_escalation`] rejects.
//! Every dispatch, fallback and reasoning-effort retry re-checks both gates,
//! preserves locked ZDR parameters, and shares one per-turn send budget.

use std::collections::BTreeMap;
use std::future::Future;

use hermes_core::reasoning_recovery::{
    classify_reasoning_rejection, ReasoningRecoveryAction, ReasoningRejectionBudget,
    ReasoningRejectionKind, MAX_REASONING_RECOVERY_SENDS,
};
use hermes_core::AgentError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::local_policy::{validate_cloud_escalation, CloudEscalationPolicy};
use crate::zdr_policy::{enforce_zdr_extra_body, validate_zdr_provider, ZdrAdapter, ZdrPolicy};

/// Wire protocol family spoken by a provider route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolFamily {
    ChatCompletions,
    Responses,
    AnthropicMessages,
}

/// Credential / trust family of a provider route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthFamily {
    ApiKey,
    ManagedOauth,
    Local,
    PluginProxy,
}

/// Static classification of a provider route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RouteClassification {
    pub protocol: ProtocolFamily,
    pub auth: AuthFamily,
}

/// Capabilities required by a turn or auxiliary call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredCapabilities {
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub images: bool,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub structured_output: bool,
    /// When true, unverified routes (`verified == false`) and unknown (`None`)
    /// required capability fields are rejected fail-closed even when no feature
    /// flags are set.
    #[serde(default)]
    pub require_verified: bool,
}

/// Advertised capabilities of a candidate model/route (`None` = unknown/unverified).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteCapabilities {
    pub tools: Option<bool>,
    pub images: Option<bool>,
    pub reasoning: Option<bool>,
    pub structured_output: Option<bool>,
    pub is_free: Option<bool>,
    pub verified: bool,
}

impl RequiredCapabilities {
    /// Returns `true` when `caps` satisfies every required capability and
    /// verification constraint.
    #[must_use]
    pub fn matches(&self, caps: &RouteCapabilities) -> bool {
        if self.require_verified && !caps.verified {
            return false;
        }
        let check = |needed: bool, advertised: Option<bool>| -> bool {
            if !needed {
                return true;
            }
            match advertised {
                Some(true) => true,
                Some(false) => false,
                None => !self.require_verified,
            }
        };
        check(self.tools, caps.tools)
            && check(self.images, caps.images)
            && check(self.reasoning, caps.reasoning)
            && check(self.structured_output, caps.structured_output)
    }
}

/// Per-profile or per-model routing rule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingRule {
    #[serde(default)]
    pub only: Vec<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub free_only: bool,
}

/// Profile-owned provider routing policy with spelling-tolerant per-model overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRoutingPolicy {
    #[serde(default)]
    pub default_rule: RoutingRule,
    #[serde(default)]
    pub model_overrides: BTreeMap<String, RoutingRule>,
}

/// Normalize a model key for spelling-tolerant override lookup by stripping a
/// leading `openrouter/` prefix, lowercasing and unifying `.` to `-`.
#[must_use]
pub fn normalize_model_override_key(model: &str) -> String {
    let trimmed = model.trim().to_ascii_lowercase();
    let stripped = trimmed.strip_prefix("openrouter/").unwrap_or(&trimmed);
    stripped.replace('.', "-")
}

impl ProviderRoutingPolicy {
    /// Resolve the effective [`RoutingRule`] for `model`, checking exact keys
    /// before spelling-tolerant normalized aliases, then falling back to
    /// `default_rule`.
    #[must_use]
    pub fn effective_rule(&self, model: &str) -> &RoutingRule {
        let trimmed = model.trim();
        if let Some(exact) = self.model_overrides.get(trimmed) {
            return exact;
        }
        let needle = normalize_model_override_key(trimmed);
        self.model_overrides
            .iter()
            .find(|(k, _)| normalize_model_override_key(k) == needle)
            .map_or(&self.default_rule, |(_, rule)| rule)
    }
}

/// Candidate route before policy authorisation and capability filtering.
#[derive(Debug, Clone)]
pub struct RouteCandidate {
    pub requested_provider: String,
    pub runtime_provider: String,
    pub base_url: Option<String>,
    pub model: String,
    pub classification: RouteClassification,
    pub capabilities: RouteCapabilities,
    pub extra_body: Option<Value>,
}

/// Candidate route verified against ZDR, cloud escalation, capabilities and routing rules.
///
/// Fields are private so callers cannot construct or mutate an [`AuthorizedRoute`]
/// outside [`authorize_and_filter_candidates`]:
///
/// ```compile_fail
/// use hermes_provider_runtime::routing_policy::{
///     AuthFamily, AuthorizedRoute, ProtocolFamily, RouteCandidate, RouteCapabilities,
///     RouteClassification,
/// };
/// let _forged = AuthorizedRoute {
///     candidate: RouteCandidate {
///         requested_provider: "openai".into(),
///         runtime_provider: "openai".into(),
///         base_url: None,
///         model: "gpt-6".into(),
///         classification: RouteClassification {
///             protocol: ProtocolFamily::ChatCompletions,
///             auth: AuthFamily::ApiKey,
///         },
///         capabilities: RouteCapabilities::default(),
///         extra_body: None,
///     },
///     zdr_adapter: None,
///     locked_extra_body: None,
/// };
/// ```
#[derive(Debug, Clone)]
pub struct AuthorizedRoute {
    candidate: RouteCandidate,
    zdr_adapter: Option<ZdrAdapter>,
    locked_extra_body: Option<Value>,
}

impl AuthorizedRoute {
    #[must_use]
    pub fn candidate(&self) -> &RouteCandidate {
        &self.candidate
    }

    #[must_use]
    pub fn zdr_adapter(&self) -> Option<ZdrAdapter> {
        self.zdr_adapter
    }

    #[must_use]
    pub fn locked_extra_body(&self) -> Option<&Value> {
        self.locked_extra_body.as_ref()
    }
}

/// Fail-closed errors returned by [`authorize_and_filter_candidates`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutingPolicyError {
    NoEligibleRoute { reasons: Vec<String> },
}

impl std::fmt::Display for RoutingPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEligibleRoute { reasons } => write!(
                f,
                "no authorised route matched policy and capability requirements: {reasons:?}"
            ),
        }
    }
}

impl std::error::Error for RoutingPolicyError {}

fn provider_entry_matches(entry: &str, requested: &str, runtime: &str) -> bool {
    entry.eq_ignore_ascii_case(requested) || entry.eq_ignore_ascii_case(runtime)
}

fn provider_matches_list(list: &[String], requested: &str, runtime: &str) -> bool {
    list.iter()
        .any(|p| provider_entry_matches(p, requested, runtime))
}

fn preferred_provider_rank(
    route: &AuthorizedRoute,
    routing_policy: &ProviderRoutingPolicy,
) -> usize {
    let order = &routing_policy.effective_rule(&route.candidate.model).order;
    order
        .iter()
        .position(|p| {
            provider_entry_matches(
                p,
                &route.candidate.requested_provider,
                &route.candidate.runtime_provider,
            )
        })
        .unwrap_or(usize::MAX)
}

fn authorize_security_gates(
    candidate: &RouteCandidate,
    extra_body: Option<&Value>,
    zdr_policy: ZdrPolicy,
    cloud_policy: CloudEscalationPolicy,
) -> Result<(Option<ZdrAdapter>, Option<Value>), AgentError> {
    let zdr_adapter = validate_zdr_provider(
        zdr_policy,
        &candidate.requested_provider,
        &candidate.runtime_provider,
        candidate.base_url.as_deref(),
    )
    .map_err(AgentError::Config)?;
    validate_cloud_escalation(
        cloud_policy,
        &candidate.requested_provider,
        &candidate.runtime_provider,
        candidate.base_url.as_deref(),
    )
    .map_err(AgentError::Config)?;
    let locked_extra_body = match zdr_adapter {
        Some(adapter) => Some(enforce_zdr_extra_body(adapter, extra_body)?),
        None => extra_body.cloned(),
    };
    Ok((zdr_adapter, locked_extra_body))
}

fn check_routing_rule(
    cand: &RouteCandidate,
    routing_policy: &ProviderRoutingPolicy,
) -> Result<(), String> {
    let rule = routing_policy.effective_rule(&cand.model);
    if !rule.only.is_empty()
        && !provider_matches_list(&rule.only, &cand.requested_provider, &cand.runtime_provider)
    {
        return Err(format!(
            "route '{}' excluded by routing_policy.only",
            cand.requested_provider
        ));
    }
    if provider_matches_list(
        &rule.ignore,
        &cand.requested_provider,
        &cand.runtime_provider,
    ) {
        return Err(format!(
            "route '{}' excluded by routing_policy.ignore",
            cand.requested_provider
        ));
    }
    if rule.free_only && cand.capabilities.is_free != Some(true) {
        return Err(format!(
            "route '{}:{}' excluded by free_only",
            cand.requested_provider, cand.model
        ));
    }
    Ok(())
}

fn authorize_candidate(
    cand: &RouteCandidate,
    zdr_policy: ZdrPolicy,
    cloud_policy: CloudEscalationPolicy,
    required: RequiredCapabilities,
    routing_policy: &ProviderRoutingPolicy,
) -> Result<AuthorizedRoute, String> {
    let (zdr_adapter, locked_extra_body) =
        authorize_security_gates(cand, cand.extra_body.as_ref(), zdr_policy, cloud_policy)
            .map_err(|err| err.to_string())?;
    if !required.matches(&cand.capabilities) {
        return Err(format!(
            "route '{}:{}' lacks required capabilities",
            cand.requested_provider, cand.model
        ));
    }
    check_routing_rule(cand, routing_policy)?;
    Ok(AuthorizedRoute {
        candidate: cand.clone(),
        zdr_adapter,
        locked_extra_body,
    })
}

/// Authorise `candidates` against `zdr_policy` and `cloud_policy` FIRST, then
/// narrow the authorised subset using `required` capabilities and `routing_policy`.
pub fn authorize_and_filter_candidates(
    candidates: &[RouteCandidate],
    zdr_policy: ZdrPolicy,
    cloud_policy: CloudEscalationPolicy,
    required: RequiredCapabilities,
    routing_policy: &ProviderRoutingPolicy,
) -> Result<Vec<AuthorizedRoute>, RoutingPolicyError> {
    let mut authorized = Vec::new();
    let mut reasons = Vec::new();
    for cand in candidates {
        match authorize_candidate(cand, zdr_policy, cloud_policy, required, routing_policy) {
            Ok(route) => authorized.push(route),
            Err(reason) => reasons.push(reason),
        }
    }
    if authorized.is_empty() {
        return Err(RoutingPolicyError::NoEligibleRoute { reasons });
    }
    authorized.sort_by_cached_key(|route| preferred_provider_rank(route, routing_policy));
    Ok(authorized)
}

/// Security gates and bounded reasoning-recovery configuration for
/// [`dispatch_with_authorized_retry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchRetryPolicy<'a> {
    pub zdr_policy: ZdrPolicy,
    pub cloud_policy: CloudEscalationPolicy,
    pub initial_effort: Option<&'a str>,
    pub wire_permitted_efforts: &'a [&'a str],
    pub reasoning_optional: bool,
}

enum NextDispatch {
    RetryWithEffort(String),
    RetryWithoutReasoning,
    Stop,
}

fn next_retry_dispatch(
    budget: &mut ReasoningRejectionBudget,
    current_effort: Option<&str>,
    err: &AgentError,
    policy: DispatchRetryPolicy<'_>,
) -> NextDispatch {
    let AgentError::LlmApi(api_msg) = err else {
        return NextDispatch::Stop;
    };
    let action = match classify_reasoning_rejection(current_effort, api_msg) {
        ReasoningRejectionKind::Effort => budget.on_effort_rejected(
            current_effort.unwrap_or_default(),
            api_msg,
            policy.wire_permitted_efforts,
            policy.reasoning_optional,
        ),
        ReasoningRejectionKind::Disable => budget.on_disable_rejected(),
        ReasoningRejectionKind::Unrelated => ReasoningRecoveryAction::GiveUp,
    };
    match action {
        ReasoningRecoveryAction::RetryEffort(next) => {
            NextDispatch::RetryWithEffort(next.to_owned())
        }
        ReasoningRecoveryAction::OmitReasoning | ReasoningRecoveryAction::OmitDisable => {
            NextDispatch::RetryWithoutReasoning
        }
        ReasoningRecoveryAction::GiveUp => NextDispatch::Stop,
    }
}

/// Dispatch a request against `route`, re-validating ZDR and cloud-escalation
/// gates before EVERY send and charging every initial and retry send against the
/// shared per-turn `budget`.
pub async fn dispatch_with_authorized_retry<T, F, Fut>(
    route: &AuthorizedRoute,
    budget: &mut ReasoningRejectionBudget,
    policy: DispatchRetryPolicy<'_>,
    mut send_fn: F,
) -> Result<T, AgentError>
where
    F: FnMut(Option<&str>, Option<Value>) -> Fut,
    Fut: Future<Output = Result<T, AgentError>>,
{
    let mut current_effort: Option<String> = policy.initial_effort.map(str::to_owned);

    loop {
        let (_, locked_body) = authorize_security_gates(
            &route.candidate,
            route.locked_extra_body.as_ref(),
            policy.zdr_policy,
            policy.cloud_policy,
        )?;
        if !budget.try_begin_send() {
            return Err(AgentError::Config(format!(
                "turn send budget exhausted ({}/{})",
                budget.sends(),
                MAX_REASONING_RECOVERY_SENDS
            )));
        }
        match send_fn(current_effort.as_deref(), locked_body).await {
            Ok(resp) => return Ok(resp),
            Err(err) => {
                match next_retry_dispatch(budget, current_effort.as_deref(), &err, policy) {
                    NextDispatch::RetryWithEffort(next) => current_effort = Some(next),
                    NextDispatch::RetryWithoutReasoning => current_effort = None,
                    NextDispatch::Stop => return Err(err),
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "routing_policy_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "routing_policy_wire_tests.rs"]
mod wire_tests;
