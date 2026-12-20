//! Provider-switch and context-exhaustion handoff orchestration (`T3C-2`).
//!
//! Coordinates destination capability checks, cloud-escalation enforcement,
//! explicit cross-provider disclosure consent, active-tool-boundary checks,
//! bounded context-exhaustion retries and deterministic handoff construction
//! without resetting session authority or spending budgets.

use std::fmt;

use hermes_agent::handoff::{
    build_handoff, AttachmentBudgetSpec, AttachmentKind, HandoffBudgetInput, HandoffError,
    HandoffPlan, HandoffRequest, HistoryEntry,
};
use hermes_core::authority::ExecutionAuthority;

use crate::{normalize_runtime_provider_name, validate_cloud_escalation, CloudEscalationPolicy};

/// Maximum automatic context-exhaustion reconstruction attempts before failing.
pub const MAX_CONTEXT_EXHAUSTION_RETRIES: u8 = 1;

/// Reason a portable handoff is being prepared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffTrigger {
    /// Operator-initiated provider or model switch.
    ProviderOrModelSwitch {
        /// Must be `true` when the normalized destination provider differs from the source.
        explicit_cross_provider_consent: bool,
    },
    /// Automatic single-shot recovery after destination context exhaustion.
    ContextExhaustion {
        /// Number of reconstruction attempts already performed for this turn.
        prior_attempts: u8,
    },
}

/// Destination model/provider capabilities resolved by the provider runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestinationCapabilities {
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
    pub context_window_tokens: u64,
    pub reserved_output_tokens: u64,
    pub safety_margin_tokens: u64,
    pub supports_images: bool,
    pub supports_other_attachments: bool,
}

/// Immutable session invariants carried across every handoff without reset.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInvariants {
    pub session_id: String,
    pub session_generation: u64,
    pub source_provider: String,
    /// Optional custom endpoint URL of the source provider (normalized for recipient comparison).
    pub source_base_url: Option<String>,
    pub active_tool_calls: usize,
    pub authority: ExecutionAuthority,
    pub spent_usd: f64,
    pub max_spend_usd: Option<f64>,
}

/// Input to [`prepare_provider_handoff`].
#[derive(Debug, Clone)]
pub struct ProviderHandoffInput<'a> {
    pub trigger: HandoffTrigger,
    pub session: &'a SessionInvariants,
    pub destination: &'a DestinationCapabilities,
    pub cloud_policy: CloudEscalationPolicy,
    pub handoff_cap_tokens: u64,
    pub system_overhead_tokens: u64,
    pub original_objective: &'a str,
    pub new_user_prompt: &'a str,
    pub attachments: &'a [AttachmentBudgetSpec],
    pub history: &'a [HistoryEntry],
}

/// Verified handoff output preserving session authority, spend state and validated endpoint.
///
/// Fields are private so callers cannot tamper with validated destination endpoints,
/// consent flags, trigger type or session invariants after preparation. Callers MUST
/// commit via [`Self::apply_to_session`] under the exclusive `&mut SessionInvariants` borrow.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedProviderHandoff {
    plan: HandoffPlan,
    trigger: HandoffTrigger,
    session_id: String,
    source_provider: String,
    source_base_url: Option<String>,
    authority: ExecutionAuthority,
    spent_usd: f64,
    max_spend_usd: Option<f64>,
    session_generation: u64,
    target_provider: String,
    target_model: String,
    target_base_url: Option<String>,
    cross_provider: bool,
}

impl PreparedProviderHandoff {
    #[must_use]
    pub fn plan(&self) -> &HandoffPlan {
        &self.plan
    }

    #[must_use]
    pub fn trigger(&self) -> HandoffTrigger {
        self.trigger
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn authority(&self) -> &ExecutionAuthority {
        &self.authority
    }

    #[must_use]
    pub fn spent_usd(&self) -> f64 {
        self.spent_usd
    }

    #[must_use]
    pub fn max_spend_usd(&self) -> Option<f64> {
        self.max_spend_usd
    }

    #[must_use]
    pub fn session_generation(&self) -> u64 {
        self.session_generation
    }

    #[must_use]
    pub fn target_provider(&self) -> &str {
        &self.target_provider
    }

    #[must_use]
    pub fn target_model(&self) -> &str {
        &self.target_model
    }

    #[must_use]
    pub fn target_base_url(&self) -> Option<&str> {
        self.target_base_url.as_deref()
    }

    #[must_use]
    pub fn cross_provider(&self) -> bool {
        self.cross_provider
    }

    /// Revalidates that session generation, active tool calls and spend have not
    /// drifted between handoff preparation and execution.
    pub fn validate_execution_boundary(
        &self,
        current_session_generation: u64,
        current_active_tool_calls: usize,
        current_spent_usd: f64,
    ) -> Result<(), HandoffSwitchError> {
        if current_active_tool_calls > 0 {
            return Err(HandoffSwitchError::ActiveToolExecutionInProgress {
                active_tool_calls: current_active_tool_calls,
            });
        }
        if current_session_generation != self.session_generation {
            return Err(HandoffSwitchError::ExecutionBoundaryChanged {
                reason: format!(
                    "session generation changed from {} to {current_session_generation}",
                    self.session_generation
                ),
            });
        }
        if !current_spent_usd.is_finite() || current_spent_usd > self.spent_usd {
            return Err(HandoffSwitchError::ExecutionBoundaryChanged {
                reason: format!(
                    "session spend drifted from {} to {current_spent_usd}",
                    self.spent_usd
                ),
            });
        }
        Ok(())
    }

    /// Atomically validates full session identity, source recipient, authority,
    /// spending limit, execution boundary, generation overflow and trigger-bound
    /// exhaustion retry allowance, then commits under the exclusive `&mut` borrow.
    /// Guarantees zero partial mutation on any validation or retry-cap failure.
    pub fn apply_to_session(
        &self,
        session: &mut SessionInvariants,
        exhaustion_retries: Option<&mut u8>,
    ) -> Result<(), HandoffSwitchError> {
        if session.session_id != self.session_id {
            return Err(HandoffSwitchError::ExecutionBoundaryChanged {
                reason: "session identity mismatch".into(),
            });
        }
        let live_src_provider = normalize_runtime_provider_name(&session.source_provider);
        let live_src_url = normalize_endpoint(session.source_base_url.as_deref())?;
        if live_src_provider != self.source_provider || live_src_url != self.source_base_url {
            return Err(HandoffSwitchError::ExecutionBoundaryChanged {
                reason: "session source recipient changed before commit".into(),
            });
        }
        if session.authority != self.authority || session.max_spend_usd != self.max_spend_usd {
            return Err(HandoffSwitchError::ExecutionBoundaryChanged {
                reason: "session authority or spending limit changed before commit".into(),
            });
        }
        self.validate_execution_boundary(
            session.session_generation,
            session.active_tool_calls,
            session.spent_usd,
        )?;
        let next_generation = session.session_generation.checked_add(1).ok_or_else(|| {
            HandoffSwitchError::ExecutionBoundaryChanged {
                reason: "session generation overflow".into(),
            }
        })?;
        match (self.trigger, exhaustion_retries) {
            (HandoffTrigger::ContextExhaustion { .. }, None) => {
                return Err(HandoffSwitchError::ExecutionBoundaryChanged {
                    reason: "context-exhaustion handoff requires authoritative retry counter"
                        .into(),
                });
            }
            (HandoffTrigger::ContextExhaustion { .. }, Some(retries)) => {
                if *retries >= MAX_CONTEXT_EXHAUSTION_RETRIES {
                    return Err(HandoffSwitchError::ExhaustionRetryLimitReached {
                        prior_attempts: *retries,
                    });
                }
                *retries += 1;
            }
            (HandoffTrigger::ProviderOrModelSwitch { .. }, Some(retries)) => {
                if *retries >= MAX_CONTEXT_EXHAUSTION_RETRIES {
                    return Err(HandoffSwitchError::ExhaustionRetryLimitReached {
                        prior_attempts: *retries,
                    });
                }
            }
            (HandoffTrigger::ProviderOrModelSwitch { .. }, None) => {}
        }
        session.source_provider = self.target_provider.clone();
        session.source_base_url = self.target_base_url.clone();
        session.session_generation = next_generation;
        Ok(())
    }
}

/// Explicit failure reasons when preparing a provider or exhaustion handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffSwitchError {
    ActiveToolExecutionInProgress {
        active_tool_calls: usize,
    },
    ExecutionBoundaryChanged {
        reason: String,
    },
    ExhaustionRetryLimitReached {
        prior_attempts: u8,
    },
    CrossProviderConsentRequired {
        from: String,
        to: String,
    },
    CloudEscalationBlocked {
        reason: String,
    },
    UnsupportedAttachment {
        provider: String,
        model: String,
        kind: &'static str,
    },
    Handoff(HandoffError),
}

impl fmt::Display for HandoffSwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ActiveToolExecutionInProgress { active_tool_calls } => write!(
                f,
                "cannot switch provider or rebuild handoff while {active_tool_calls} tool call(s) are still active"
            ),
            Self::ExecutionBoundaryChanged { reason } => {
                write!(f, "session state changed before handoff execution: {reason}")
            }
            Self::ExhaustionRetryLimitReached { prior_attempts } => write!(
                f,
                "context-exhaustion handoff retry limit reached ({prior_attempts} prior attempt(s)); manual intervention required"
            ),
            Self::CrossProviderConsentRequired { from, to } => write!(
                f,
                "switching from provider '{from}' to '{to}' requires explicit cross-provider disclosure consent"
            ),
            Self::CloudEscalationBlocked { reason } => write!(f, "{reason}"),
            Self::UnsupportedAttachment {
                provider,
                model,
                kind,
            } => write!(
                f,
                "destination '{provider}/{model}' does not support {kind} attachments in this turn"
            ),
            Self::Handoff(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for HandoffSwitchError {}

impl From<HandoffError> for HandoffSwitchError {
    fn from(value: HandoffError) -> Self {
        Self::Handoff(value)
    }
}

/// Parses and normalizes an endpoint URL using structured WHATWG URL parsing,
/// requiring `http`/`https` with a valid host and rejecting any embedded userinfo
/// or malformed authority (such as `https:///user@host/v1`).
fn normalize_endpoint(url: Option<&str>) -> Result<Option<String>, HandoffSwitchError> {
    let Some(raw) = url else {
        return Ok(None);
    };
    if raw.chars().any(char::is_control) {
        return Err(HandoffSwitchError::CloudEscalationBlocked {
            reason: "endpoint URL must not contain control characters".into(),
        });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed =
        url::Url::parse(trimmed).map_err(|_| HandoffSwitchError::CloudEscalationBlocked {
            reason: "endpoint URL is malformed".into(),
        })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || parsed.cannot_be_a_base()
    {
        return Err(HandoffSwitchError::CloudEscalationBlocked {
            reason: "endpoint URL must use http or https scheme".into(),
        });
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(HandoffSwitchError::CloudEscalationBlocked {
            reason: "endpoint URL must not contain userinfo".into(),
        });
    }
    // Reject non-canonical prefixes (`https:///...`, `https:\\...`, `https:a...`) and
    // raw `@` in authority (including empty userinfo `https://@host`).
    let scheme_prefix = format!("{}://", parsed.scheme());
    if !trimmed
        .get(..scheme_prefix.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&scheme_prefix))
    {
        return Err(HandoffSwitchError::CloudEscalationBlocked {
            reason: "endpoint URL has non-canonical authority prefix".into(),
        });
    }
    let after = &trimmed[scheme_prefix.len()..];
    if after.is_empty() || after.starts_with('/') || after.starts_with('\\') {
        return Err(HandoffSwitchError::CloudEscalationBlocked {
            reason: "endpoint URL has non-canonical authority prefix".into(),
        });
    }
    let raw_authority = after.split(['/', '\\', '?', '#']).next().unwrap_or(after);
    if raw_authority.contains('@') {
        return Err(HandoffSwitchError::CloudEscalationBlocked {
            reason: "endpoint URL must not contain userinfo".into(),
        });
    }
    Ok(Some(parsed.as_str().to_owned()))
}

fn recipient_label(provider: &str, endpoint: Option<&str>) -> String {
    match endpoint {
        Some(url) => format!("{provider}@{url}"),
        None => provider.to_owned(),
    }
}

/// Validates switch boundaries, cloud-escalation policy, attachment support and
/// builds a deterministic portable handoff without resetting authority or spend.
pub fn prepare_provider_handoff(
    input: &ProviderHandoffInput<'_>,
) -> Result<PreparedProviderHandoff, HandoffSwitchError> {
    if input.session.active_tool_calls > 0 {
        return Err(HandoffSwitchError::ActiveToolExecutionInProgress {
            active_tool_calls: input.session.active_tool_calls,
        });
    }

    let src_norm = normalize_runtime_provider_name(&input.session.source_provider);
    let dst_norm = normalize_runtime_provider_name(&input.destination.provider);
    let src_endpoint = normalize_endpoint(input.session.source_base_url.as_deref())?;
    let dst_endpoint = normalize_endpoint(input.destination.base_url.as_deref())?;
    let cross_provider = src_norm != dst_norm || src_endpoint != dst_endpoint;
    let src_label = recipient_label(&src_norm, src_endpoint.as_deref());
    let dst_label = recipient_label(&dst_norm, dst_endpoint.as_deref());

    match input.trigger {
        HandoffTrigger::ContextExhaustion { prior_attempts } => {
            if prior_attempts >= MAX_CONTEXT_EXHAUSTION_RETRIES {
                return Err(HandoffSwitchError::ExhaustionRetryLimitReached { prior_attempts });
            }
            if cross_provider {
                return Err(HandoffSwitchError::CrossProviderConsentRequired {
                    from: src_label,
                    to: dst_label,
                });
            }
        }
        HandoffTrigger::ProviderOrModelSwitch {
            explicit_cross_provider_consent,
        } => {
            if cross_provider && !explicit_cross_provider_consent {
                return Err(HandoffSwitchError::CrossProviderConsentRequired {
                    from: src_label,
                    to: dst_label,
                });
            }
        }
    }

    validate_cloud_escalation(
        input.cloud_policy,
        &input.destination.provider,
        &dst_norm,
        dst_endpoint.as_deref(),
    )
    .map_err(|reason| HandoffSwitchError::CloudEscalationBlocked { reason })?;

    for att in input.attachments {
        match att.kind {
            AttachmentKind::Image if !input.destination.supports_images => {
                return Err(HandoffSwitchError::UnsupportedAttachment {
                    provider: input.destination.provider.clone(),
                    model: input.destination.model.clone(),
                    kind: "image",
                });
            }
            AttachmentKind::Other if !input.destination.supports_other_attachments => {
                return Err(HandoffSwitchError::UnsupportedAttachment {
                    provider: input.destination.provider.clone(),
                    model: input.destination.model.clone(),
                    kind: "other",
                });
            }
            _ => {}
        }
    }

    let request = HandoffRequest {
        session_id: input.session.session_id.clone(),
        original_objective: input.original_objective.to_string(),
        new_user_prompt: input.new_user_prompt.to_string(),
        current_attachments: input.attachments.to_vec(),
        history: input.history.to_vec(),
        budget: HandoffBudgetInput {
            handoff_cap: input.handoff_cap_tokens,
            destination_context_window: input.destination.context_window_tokens,
            system_overhead_tokens: input.system_overhead_tokens,
            // `build_handoff` computes `estimate_text_tokens(new_user_prompt)` + attachments
            // and uses `computed.max(new_prompt_tokens)`.
            new_prompt_tokens: 0,
            reserved_output_tokens: input.destination.reserved_output_tokens,
            safety_margin_tokens: input.destination.safety_margin_tokens,
        },
    };
    let plan = build_handoff(&request)?;

    Ok(PreparedProviderHandoff {
        plan,
        trigger: input.trigger,
        session_id: input.session.session_id.clone(),
        source_provider: src_norm,
        source_base_url: src_endpoint,
        authority: input.session.authority.clone(),
        spent_usd: input.session.spent_usd,
        max_spend_usd: input.session.max_spend_usd,
        session_generation: input.session.session_generation,
        target_provider: dst_norm,
        target_model: input.destination.model.clone(),
        target_base_url: dst_endpoint,
        cross_provider,
    })
}

#[cfg(test)]
#[path = "handoff_switch_tests.rs"]
mod tests;
