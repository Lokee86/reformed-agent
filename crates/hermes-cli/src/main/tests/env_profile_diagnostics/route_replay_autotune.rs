#[test]
fn route_health_filters_sorts_and_summarises_the_same_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routes.json");
    let (entries, summary) = load_route_health(&path).unwrap();
    assert!(entries.is_empty());
    assert_eq!(summary.overall, "unknown");
    assert_eq!(summary.average_score, 0.0);

    let mut state = RouteLearningStateRecord::default();
    state.entries.insert("unused".into(), Default::default());
    for (key, rate, latency, failures, tier) in [
        ("b", 1.0, 0.0, 0, "healthy"),
        ("a", 1.0, 0.0, 0, "healthy"),
        ("c", 0.6, 2500.0, 0, "watch"),
        ("d", 0.6, 10000.0, 3, "degraded"),
        ("e", 0.3, 10000.0, 5, "critical"),
    ] {
        state.entries.insert(
            key.into(),
            RouteLearningStatsRecord {
                samples: 20,
                success_rate: rate,
                avg_latency_ms: latency,
                consecutive_failures: failures,
                updated_at_unix_ms: 0,
            },
        );
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        let (entries, summary) = load_route_health(&path).unwrap();
        assert_eq!(summary.overall, tier);
        assert_eq!(summary.entries, state.entries.len() - 1);
        assert_eq!(entries.last().unwrap().tier, tier);
        if tier == "critical" {
            let keys: Vec<_> = entries.iter().map(|e| e.key.as_str()).collect();
            assert_eq!(keys, ["a", "b", "c", "d", "e"]);
            let average = entries.iter().map(|e| e.health_score).sum::<f64>() / 5.0;
            assert_eq!(
                serde_json::json!(summary),
                serde_json::json!({
                    "entries": 5, "overall": "critical", "average_score": average,
                    "healthy": 2, "watch": 1, "degraded": 1, "critical": 1,
                })
            );
        }
    }
    std::fs::write(&path, "{").unwrap();
    assert!(matches!(
        load_route_health(&path),
        Err(AgentError::Config(_))
    ));
}

#[test]
fn route_health_orders_tied_scores_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routes.json");
    let mut state = RouteLearningStateRecord::default();
    for key in ["k9", "k8", "k7", "k6", "k5", "k4", "k3", "k2", "k1", "k0"] {
        state.entries.insert(
            key.into(),
            RouteLearningStatsRecord {
                samples: 20,
                success_rate: 1.0,
                avg_latency_ms: 0.0,
                consecutive_failures: 0,
                updated_at_unix_ms: 0,
            },
        );
    }
    std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    let (entries, _) = load_route_health(&path).unwrap();
    let keys: Vec<_> = entries.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(
        keys,
        ["k0", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]
    );
}

#[test]
fn route_health_tier_marks_failure_streak_critical() {
    let stats = RouteLearningStatsRecord {
        samples: 8,
        success_rate: 0.61,
        avg_latency_ms: 2200.0,
        consecutive_failures: 6,
        updated_at_unix_ms: 1_700_000_000_000,
    };
    let (tier, reasons, score) = route_health_tier(&stats, route_learning_score(&stats));
    assert_eq!(tier, "critical");
    assert!(reasons.contains(&"failure_streak_critical"));
    assert!(score >= 0.0);
}

#[test]
fn replay_integrity_detects_chain_break() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let replay = tmp.path().join("session.jsonl");
    std::fs::write(
        &replay,
        r#"{"seq":1,"event":"a","prev_hash":"seed","event_hash":"h1","payload":{"ok":true}}
{"seq":2,"event":"b","prev_hash":"BROKEN","event_hash":"h2","payload":{"ok":true}}
"#,
    )
    .expect("write replay");

    let summary = replay_integrity_for_file(&replay);
    assert_eq!(summary.events, 2);
    assert!(!summary.hash_chain_ok);
}

#[test]
fn replay_manifest_aggregates_counts() {
    let items = vec![
        ReplayIntegritySummary {
            file: "a.jsonl".to_string(),
            checksum_sha256: Some("abc".to_string()),
            events: 3,
            invalid_lines: 0,
            hash_chain_ok: true,
            last_event_hash: Some("h1".to_string()),
        },
        ReplayIntegritySummary {
            file: "b.jsonl".to_string(),
            checksum_sha256: Some("def".to_string()),
            events: 2,
            invalid_lines: 1,
            hash_chain_ok: false,
            last_event_hash: Some("h2".to_string()),
        },
    ];
    let manifest = replay_manifest_json(&items);
    assert_eq!(manifest["totals"]["files"], 2);
    assert_eq!(manifest["totals"]["events"], 5);
    assert_eq!(manifest["totals"]["invalid_lines"], 1);
    assert_eq!(manifest["totals"]["hash_chain_ok"], false);
}

#[test]
fn parse_simple_env_file_supports_export_lines() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let env_path = tmp.path().join("route-autotune.env");
    std::fs::write(
        &env_path,
        "# comment\nexport HERMES_SMART_ROUTING_LEARNING_ALPHA=0.240\nHERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS=0.110\n",
    )
    .expect("write env");
    let parsed = parse_simple_env_file(&env_path);
    assert_eq!(
        parsed
            .get("HERMES_SMART_ROUTING_LEARNING_ALPHA")
            .map(String::as_str),
        Some("0.240")
    );
    assert_eq!(
        parsed
            .get("HERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS")
            .map(String::as_str),
        Some("0.110")
    );
}

#[test]
fn apply_route_autotune_env_overrides_sets_missing_keys_only() {
    use clap::Parser;

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = tmp.path().join("cfg");
    let cli = Cli::parse_from([
        "reformed",
        "--config-dir",
        cfg.to_str().expect("utf8 path"),
        "status",
    ]);
    let env_path = route_autotune_env_path_for_cli(&cli);
    if let Some(parent) = env_path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(
        &env_path,
        "HERMES_SMART_ROUTING_LEARNING_ALPHA=0.300\nHERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN=0.050\n",
    )
    .expect("write env");

    std::env::remove_var("HERMES_SMART_ROUTING_LEARNING_ALPHA");
    std::env::set_var("HERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN", "0.999");
    let applied = apply_route_autotune_env_overrides(&cli);
    assert!(applied
        .iter()
        .any(|k| k == "HERMES_SMART_ROUTING_LEARNING_ALPHA"));
    assert_eq!(
        std::env::var("HERMES_SMART_ROUTING_LEARNING_ALPHA").ok(),
        Some("0.300".to_string())
    );
    assert_eq!(
        std::env::var("HERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN").ok(),
        Some("0.999".to_string()),
        "explicit env var should not be overridden"
    );
    std::env::remove_var("HERMES_SMART_ROUTING_LEARNING_ALPHA");
    std::env::remove_var("HERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN");
}

#[test]
fn build_route_autotune_plan_raises_bias_for_critical_health() {
    use clap::Parser;

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = tmp.path().join("cfg");
    let cli = Cli::parse_from([
        "reformed",
        "--config-dir",
        cfg.to_str().expect("utf8 path"),
        "status",
    ]);
    let summary = RouteHealthSummary {
        entries: 1,
        overall: "critical",
        average_score: 0.2,
        critical: 1,
        ..Default::default()
    };
    let plan = build_route_autotune_plan(
        &cli,
        Path::new("/tmp/route-learning.json"),
        Path::new("/tmp/route-health.json"),
        &summary,
    );
    let cheap_bias = plan
        .overrides
        .get("HERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    let switch_margin = plan
        .overrides
        .get("HERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    assert!(cheap_bias >= 0.14);
    assert!(switch_margin >= 0.05);
    assert_eq!(plan.confidence, "low");
}
