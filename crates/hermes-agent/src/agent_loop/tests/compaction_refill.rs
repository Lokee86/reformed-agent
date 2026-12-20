// Rapid-refill guard wired into automatic compaction (upstream PR #173036).

type RefillStatusRows = Arc<std::sync::Mutex<Vec<(String, String)>>>;

fn refill_agent_with(config: AgentConfig) -> (AgentLoop, RefillStatusRows) {
    let rows: RefillStatusRows = Arc::default();
    let sink = rows.clone();
    let callbacks = AgentCallbacks {
        status_callback: Some(Arc::new(move |kind, msg| {
            sink.lock()
                .expect("status rows")
                .push((kind.to_string(), msg.to_string()));
        })),
        ..Default::default()
    };
    let agent = AgentLoop::new(
        config,
        Arc::new(ToolRegistry::new()),
        Arc::new(DummyProvider),
    )
    .with_callbacks(callbacks);
    (agent, rows)
}

fn refill_agent() -> (AgentLoop, RefillStatusRows) {
    refill_agent_with(AgentConfig::default())
}

/// Leave the agent's watch 2 marginal rapid refills down, with a third
/// marginal compaction against `threshold` just cleared at `threshold - 10`:
/// the next crossing pauses automatic compaction.
fn arm_third_strike(agent: &AgentLoop, threshold: usize) {
    let mut watch = agent.refill_watch();
    for _ in 0..2 {
        watch.note_compacted();
        watch.note_reading(threshold - 10, threshold);
        let gate = watch.gate(threshold + 1, threshold, threshold / 4 * 5);
        assert_eq!(gate, crate::context::refill_watch::RefillGate::Compact);
    }
    watch.note_compacted();
    watch.note_reading(threshold - 10, threshold);
}

/// `count` messages of 140 characters each, tagged with private text.
fn refill_context(max_chars: usize, count: usize) -> ContextManager {
    let mut ctx = ContextManager::new(max_chars);
    for i in 0..count {
        let body = format!("PRIVATE-TURN-{i:02}-{}", "x".repeat(124));
        ctx.add_message(if i % 2 == 0 {
            Message::user(body)
        } else {
            Message::assistant(&body)
        });
    }
    ctx
}

fn compactions(rows: &RefillStatusRows) -> Vec<String> {
    rows.lock()
        .expect("status rows")
        .iter()
        .filter(|(_, msg)| msg.contains("triggering compression"))
        .map(|(_, msg)| msg.clone())
        .collect()
}

#[test]
fn automatic_compaction_starts_only_over_the_threshold() {
    let (agent, rows) = refill_agent();
    let mut ctx = ContextManager::new(1_000);
    ctx.add_message(Message::user("x".repeat(800)));
    agent.auto_compress_if_over_threshold(&mut ctx);
    assert!(compactions(&rows).is_empty());
    ctx.add_message(Message::assistant("y"));
    agent.auto_compress_if_over_threshold(&mut ctx);
    assert_eq!(
        compactions(&rows),
        ["Context pressure at 80%, triggering compression"]
    );
}

#[test]
fn refill_pause_skips_elective_compaction_and_warns_once_without_content() {
    let (agent, rows) = refill_agent();
    arm_third_strike(&agent, 800);
    // 6 x 140 = 840: over the 800 threshold, under the 900 midpoint.
    let mut ctx = refill_context(1_000, 6);
    let before = ctx.get_messages().to_vec();
    agent.auto_compress_if_over_threshold(&mut ctx);
    agent.auto_compress_if_over_threshold(&mut ctx);

    assert_eq!(ctx.get_messages(), before.as_slice());
    assert!(compactions(&rows).is_empty());
    let rows = rows.lock().expect("status rows");
    let warnings: Vec<_> = rows
        .iter()
        .filter(|(_, msg)| msg.contains("Pausing automatic summaries"))
        .collect();
    assert_eq!(warnings.len(), 1, "{rows:?}");
    let (kind, warning) = warnings[0];
    assert_eq!(kind, "lifecycle");
    assert!(
        warning.starts_with("Pausing automatic summaries:"),
        "{warning}"
    );
    assert!(warning.chars().count() <= 199, "{warning}");
    assert!(!warning.contains("PRIVATE"), "{warning}");
    assert!(warning.contains("~790 of 800 chars"), "{warning}");
    assert!(warning.contains("within 1 tool turn(s)"), "{warning}");
}

#[test]
fn a_paused_agent_still_compacts_past_the_midpoint_and_over_the_limit() {
    let (agent, rows) = refill_agent();
    arm_third_strike(&agent, 800);
    agent.auto_compress_if_over_threshold(&mut refill_context(1_000, 6));
    assert!(agent.refill_watch().tripped());
    assert!(compactions(&rows).is_empty());
    // 7 x 140 = 980: past the 900 midpoint between the 800 threshold and
    // the 1,000 limit, so it compacts.
    let mut ctx = refill_context(1_000, 7);
    agent.auto_compress_if_over_threshold(&mut ctx);
    assert_eq!(compactions(&rows).len(), 1);
    assert!(ctx.get_messages().len() < 7, "older turns were summarised");
    // 8 x 140 = 1,120: over the limit.
    agent.auto_compress_if_over_threshold(&mut refill_context(1_000, 8));
    assert_eq!(compactions(&rows).len(), 2);
    assert!(agent.refill_watch().tripped());
}

#[test]
fn refill_watch_scores_automatic_compactions_on_the_next_check() {
    let (agent, rows) = refill_agent();
    // 60 x 140 = 8,400 over the 8,000 threshold: compacts and arms the verdict.
    let mut ctx = refill_context(10_000, 60);
    agent.auto_compress_if_over_threshold(&mut ctx);
    assert_eq!(
        compactions(&rows),
        ["Context pressure at 84%, triggering compression"]
    );
    let after = ctx.total_chars();
    assert!(
        after < 7_200,
        "the compaction cleared the threshold: {after}"
    );
    // The verdict lands marginally under the threshold, at 7,950.
    ctx.add_message(Message::user("v".repeat(7_950 - after)));
    agent.auto_compress_if_over_threshold(&mut ctx);
    assert_eq!(agent.refill_watch().strikes(), 0);
    // One ordinary turn later the context is over again: a strike.
    ctx.add_message(Message::assistant("w".repeat(140)));
    agent.auto_compress_if_over_threshold(&mut ctx);
    assert_eq!(agent.refill_watch().strikes(), 1);
    assert_eq!(compactions(&rows).len(), 2);
}

#[test]
fn a_paused_preflight_reports_no_compression() {
    let (agent, rows) = refill_agent();
    arm_third_strike(&agent, 800);
    agent.preflight_context_compress_with_status(&mut refill_context(1_000, 6));
    let rows = rows.lock().expect("status rows");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].1.starts_with("Pausing automatic summaries:"));
    assert!(!rows[0].1.contains("compressing") && !rows[0].1.contains("compression"));
}

#[test]
fn a_cold_cache_compaction_is_scored_like_an_automatic_one() {
    let session = "refill-cold-cache-session";
    let (agent, _rows) = refill_agent_with(AgentConfig {
        session_id: Some(session.to_string()),
        prompt_caching: hermes_config::PromptCachingConfig {
            compact_when_cold: true,
            ..Default::default()
        },
        ..AgentConfig::default()
    });
    arm_third_strike(&agent, 8_000);
    agent.refill_watch().gate(8_001, 8_000, 10_000);
    assert!(agent.refill_watch().tripped());
    let cold = Instant::now()
        .checked_sub(Duration::from_secs(7_200))
        .expect("2 hours ago");
    crate::context::tool_result_prune::record_cache_touch_at(session, cold);
    let mut ctx = refill_context(10_000, 60);
    agent.prune_tool_results_on_cold_cache(&mut ctx, &[]);
    assert!(ctx.total_chars() < 7_200, "{}", ctx.total_chars());
    // Its verdict: real headroom lifts the pause.
    agent.auto_compress_if_over_threshold(&mut ctx);
    assert!(!agent.refill_watch().tripped());
}

#[test]
fn a_tool_scope_copy_keeps_the_refill_pause() {
    let (agent, _rows) = refill_agent();
    arm_third_strike(&agent, 800);
    agent.refill_watch().gate(801, 800, 1_000);
    // The CLI narrows the tools of the same conversation with this copy.
    let narrowed = agent.clone_with_tool_registry(Arc::new(ToolRegistry::new()));
    assert!(narrowed.refill_watch().tripped());
    assert_eq!(*narrowed.refill_watch(), *agent.refill_watch());
}
