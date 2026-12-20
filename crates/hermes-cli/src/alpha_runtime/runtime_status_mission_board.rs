pub fn summarize_objective_contract(contract: &ObjectiveContract) -> String {
    let terms = contract
        .utility
        .terms
        .iter()
        .map(|t| format!("{}:{:.2}", t.name, t.weight))
        .collect::<Vec<_>>()
        .join(", ");
    let constraints = contract
        .utility
        .hard_constraints
        .iter()
        .map(|c| c.expression.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "objective_id: {}\nlifecycle_status: {}\nbehavior_mode: {}\nwait_barrier: {}\nconfidence: {:.2}\nutility_terms: {}\nhard_constraints: {}\nhorizons: {}",
        contract.id,
        canonical_objective_lifecycle_status(&contract.lifecycle_status),
        canonical_objective_behavior_mode(&contract.behavior_mode),
        summarize_objective_wait_barrier(contract),
        contract.confidence,
        terms,
        constraints,
        contract
            .horizons
            .iter()
            .map(|h| h.horizon.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub async fn render_mission_board(
    current_model: &str,
    session_objective: Option<&str>,
    background_counts: (usize, usize, usize, usize),
) -> Result<String, AgentError> {
    ensure_alpha_runtime_bootstrap(false)?;
    let loops = load_alpha_loops()?;
    let runtime = refresh_loop_runtime_state(&loops, background_counts)?;
    let objective = load_objective_contract()?;
    let subagents = load_subagent_registry()?;
    let ctx_policy = load_contextlattice_policy()?;
    let ctx_status = contextlattice_status().await;
    let provider_rows = provider_router_snapshot(6).await;
    let oauth_rows = oauth_session_sentinel();
    Ok(format_mission_board(&MissionBoardContext {
        current_model,
        session_objective,
        ctx_status: &ctx_status,
        ctx_policy: &ctx_policy,
        objective: objective.as_ref(),
        subagents: &subagents,
        runtime: &runtime,
        provider_rows: &provider_rows,
        oauth_rows: &oauth_rows,
    }))
}

struct MissionBoardContext<'a> {
    current_model: &'a str,
    session_objective: Option<&'a str>,
    ctx_status: &'a ContextLatticeStatus,
    ctx_policy: &'a ContextLatticePolicy,
    objective: Option<&'a ObjectiveContract>,
    subagents: &'a SubagentRegistry,
    runtime: &'a LoopRuntimeState,
    provider_rows: &'a [ProviderRouteCandidate],
    oauth_rows: &'a [OAuthTokenStatus],
}

fn format_mission_board(ctx: &MissionBoardContext<'_>) -> String {
    let mut out = String::new();
    out.push_str("Mission Control\n\n");
    out.push_str(&format!(
        "session_objective: {}\n",
        ctx.session_objective
            .unwrap_or("(none; use /objective <text>)")
    ));
    out.push_str(&format!("model: {}\n", ctx.current_model));
    out.push_str(&format!(
        "reasoning_policy_recommendation: {}\n\n",
        recommend_reasoning_level_from_text(ctx.session_objective.unwrap_or(ctx.current_model))
    ));

    out.push_str("ContextLattice\n");
    out.push_str(&format!("- {}\n", ctx.ctx_status.health_line));
    out.push_str(&format!("- {}\n", ctx.ctx_status.preflight_line));
    out.push_str(&format!(
        "- policy: preflight={} context_pack_on_start={} degradation_aware={} readback_required={}\n",
        ctx.ctx_policy.preflight_required,
        ctx.ctx_policy.auto_context_pack_on_mission_start,
        ctx.ctx_policy.degradation_aware_planning,
        ctx.ctx_policy.readback_verification_required
    ));
    out.push_str(&format!(
        "- retrieval: mode={} grounding_required={} retrieval_debug={} broaden_scope={} recency_pass={}\n",
        ctx.ctx_policy.preferred_retrieval_mode,
        ctx.ctx_policy.include_grounding_required,
        ctx.ctx_policy.include_retrieval_debug_for_execution,
        ctx.ctx_policy.broaden_scope_on_zero_hits,
        ctx.ctx_policy.scoped_recency_pass_before_finalize
    ));
    out.push_str(&format!(
        "- integrity: contradiction_check={} numeric_verbatim={} project_scoping={} checkpoint_payload_contract={}\n",
        ctx.ctx_policy.contradiction_check_across_layers,
        ctx.ctx_policy.numeric_fact_verbatim_copy,
        ctx.ctx_policy.required_project_scoping,
        ctx.ctx_policy.checkpoint_payload_requires_project_file_topic
    ));
    out.push_str(&format!(
        "- retries: deep={:?} regular={:?} sinks={}\n\n",
        ctx.ctx_policy.deep_retry_budget_secs,
        ctx.ctx_policy.regular_retry_budget_secs,
        ctx.ctx_policy.summary_sink_order.join(",")
    ));

    out.push_str("Objective Contract\n");
    if let Some(contract) = ctx.objective {
        out.push_str(&format!("- updated_at: {}\n", contract.updated_at));
        out.push_str(&format!(
            "- {}\n",
            summarize_objective_contract(contract).replace('\n', " | ")
        ));
    } else {
        out.push_str("- no persisted objective contract yet\n");
    }
    out.push('\n');

    out.push_str("Subagent Runtime\n");
    out.push_str(&format!(
        "- deterministic_lineage={} durable_checkpoints={} contradiction_detection={}\n",
        ctx.subagents.deterministic_lineage,
        ctx.subagents.durable_checkpoints,
        ctx.subagents.contradiction_detection
    ));
    out.push_str(&format!(
        "- profiles={} (skill-affinity registry active)\n\n",
        ctx.subagents.profiles.len()
    ));

    out.push_str("Loop Runtime\n");
    out.push_str(&format!(
        "- loops={} queue_pending={} replayable={} orphaned={}\n",
        ctx.runtime.loops.len(),
        ctx.runtime.queue_pending,
        ctx.runtime.queue_replayable,
        ctx.runtime.orphaned_events
    ));
    for row in ctx.runtime.loops.iter().take(8) {
        out.push_str(&format!(
            "  - {} status={} health={:.2} success={} failure={}\n",
            row.id, row.last_status, row.health_score, row.success_count, row.failure_count
        ));
    }
    out.push('\n');

    out.push_str("Provider Intelligence (top candidates)\n");
    for row in ctx.provider_rows {
        out.push_str(&format!(
            "- {}:{} score={:.2} tools={} reasoning={} ctx={}\n",
            row.provider,
            row.model,
            row.score,
            row.supports_tools,
            row.supports_reasoning,
            row.context_window
        ));
    }
    out.push('\n');

    out.push_str("OAuth Sentinel\n");
    if ctx.oauth_rows.is_empty() {
        out.push_str("- no token expiry metadata detected\n");
    } else {
        for row in ctx.oauth_rows {
            out.push_str(&format!(
                "- provider={} expires_at={} status={}\n",
                row.provider, row.expires_at, row.status
            ));
        }
    }
    out
}

pub fn utility_terms_from_contract() -> Result<HashMap<String, f64>, AgentError> {
    let Some(contract) = load_objective_contract()? else {
        return Ok(HashMap::new());
    };
    Ok(contract
        .utility
        .terms
        .iter()
        .map(|term| (term.name.clone(), term.weight))
        .collect())
}
