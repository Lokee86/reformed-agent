use super::*;

fn test_cli() -> Cli {
    <Cli as clap::Parser>::try_parse_from(["hermes"]).expect("parse default cli")
}

fn stats(
    samples: u32,
    updated_at_unix_ms: i64,
    success_rate: f64,
    avg_latency_ms: f64,
    consecutive_failures: u32,
) -> RouteLearningStatsRecord {
    serde_json::from_value(serde_json::json!({
        "samples": samples,
        "updated_at_unix_ms": updated_at_unix_ms,
        "success_rate": success_rate,
        "avg_latency_ms": avg_latency_ms,
        "consecutive_failures": consecutive_failures,
    }))
    .expect("build stats record")
}

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn effective_stats_zero_samples_is_none() {
    let s = stats(0, 1_000, 0.5, 1000.0, 0);
    assert!(route_learning_effective_stats(&s, 2_000).is_none());
}

#[test]
fn effective_stats_without_timestamp_is_unchanged() {
    let s = stats(3, 0, 0.4, 4000.0, 2);
    let out = route_learning_effective_stats(&s, 123_456_789).expect("some");
    assert_eq!(out.samples, 3);
    assert_eq!(out.consecutive_failures, 2);
    assert!(approx(out.success_rate, 0.4));
    assert!(approx(out.avg_latency_ms, 4000.0));
}

#[test]
fn effective_stats_zero_age_is_unchanged() {
    let s = stats(10, 1_000_000, 0.5, 3800.0, 4);
    let out = route_learning_effective_stats(&s, 1_000_000).expect("some");
    assert_eq!(out.samples, 10);
    assert_eq!(out.consecutive_failures, 4);
    assert!(approx(out.success_rate, 0.5));
    assert!(approx(out.avg_latency_ms, 3800.0));
}

#[test]
fn effective_stats_expired_by_ttl_is_none() {
    let updated = 1_000_000;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000;
    let s = stats(10, updated, 0.5, 3800.0, 4);
    assert!(route_learning_effective_stats(&s, updated + eight_days_ms).is_none());
}

#[test]
fn effective_stats_decays_toward_baseline() {
    let updated = 1_000_000;
    let one_day_ms = 24 * 60 * 60 * 1000;
    let s = stats(10, updated, 0.5, 3800.0, 4);
    let out = route_learning_effective_stats(&s, updated + one_day_ms).expect("some");
    assert!((out.success_rate - 0.7).abs() < 1e-6);
    assert!((out.avg_latency_ms - 2800.0).abs() < 1e-6);
    assert_eq!(out.consecutive_failures, 2);
    assert_eq!(out.samples, 5);
}

#[test]
fn route_health_tier_low_success_is_critical() {
    let s = stats(10, 1, 0.4, 1000.0, 0);
    let (tier, reasons, _) = route_health_tier(&s, 0.9);
    assert_eq!(tier, "critical");
    assert!(reasons.contains(&"low_success_rate"));
}

#[test]
fn route_health_tier_watch_reasons() {
    let s = stats(10, 1, 0.9, 4000.0, 3);
    let (_, reasons, _) = route_health_tier(&s, 0.5);
    assert!(reasons.contains(&"failure_streak_watch"));
    assert!(reasons.contains(&"latency_watch"));

    let s2 = stats(10, 1, 0.9, 6000.0, 0);
    let (_, reasons2, _) = route_health_tier(&s2, 0.5);
    assert_eq!(reasons2, ["high_latency"]);
}

#[test]
fn route_health_tier_score_bands() {
    let s = stats(10, 1, 0.9, 1000.0, 0);
    let (t1, r1, h1) = route_health_tier(&s, 0.8);
    assert_eq!(t1, "healthy");
    assert!(r1.is_empty());
    assert!((h1 - (1.1 / 1.2)).abs() < 1e-9);
    assert_eq!(route_health_tier(&s, 0.4).0, "watch");
    assert_eq!(route_health_tier(&s, 0.2).0, "degraded");
    let (t4, _, h4) = route_health_tier(&s, 0.0);
    assert_eq!(t4, "critical");
    assert!((h4 - 0.25).abs() < 1e-9);
}

#[test]
fn load_state_missing_file_returns_empty() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().join("missing.json");
    let state = load_route_learning_state_for_cli(&p).expect("expected ok");
    assert_eq!(state.schema_version, 1);
    assert!(state.entries.is_empty());
}

#[test]
fn load_state_parses_valid_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().join("route-learning.json");
    let body = serde_json::json!({
        "schema_version": 1,
        "saved_at_unix_ms": 5,
        "entries": {
            "openai/gpt": {
                "samples": 7,
                "updated_at_unix_ms": 42,
                "success_rate": 0.8,
                "avg_latency_ms": 1500.0,
                "consecutive_failures": 1,
            }
        }
    });
    std::fs::write(&p, serde_json::to_string(&body).expect("ser")).expect("write");
    let state = load_route_learning_state_for_cli(&p).expect("expected ok");
    assert_eq!(state.saved_at_unix_ms, 5);
    assert_eq!(state.entries.len(), 1);
    let s = state.entries.get("openai/gpt").expect("entry");
    assert_eq!(s.samples, 7);
    assert_eq!(s.updated_at_unix_ms, 42);
    assert_eq!(s.consecutive_failures, 1);
}

#[test]
fn load_state_invalid_json_is_config_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().join("route-learning.json");
    std::fs::write(&p, "not json {").expect("write");
    let err = load_route_learning_state_for_cli(&p).expect_err("expected config error");
    assert!(
        matches!(&err, AgentError::Config(msg) if msg.contains("parse")),
        "got {err:?}"
    );
}

#[test]
fn load_state_directory_is_io_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().join("subdir");
    std::fs::create_dir_all(&p).expect("mkdir");
    let err = load_route_learning_state_for_cli(&p).expect_err("expected io error");
    assert!(
        matches!(&err, AgentError::Io(msg) if msg.contains("read")),
        "got {err:?}"
    );
}

#[test]
fn autotune_plan_degraded_single_route() {
    let cli = test_cli();
    let learning = std::path::PathBuf::from("/tmp/learn.json");
    let report = std::path::PathBuf::from("/tmp/report.json");
    let summary = RouteHealthSummary {
        entries: 1,
        overall: "degraded",
        average_score: 0.8,
        degraded: 1,
        ..Default::default()
    };
    let plan = build_route_autotune_plan(&cli, &learning, &report, &summary);
    assert_eq!(plan.confidence, "low");
    assert_eq!(
        plan.reasons,
        vec![
            "low_evidence_sample".to_string(),
            "degraded_routes_detected".to_string(),
            "average_health_high".to_string()
        ]
    );
    assert_eq!(plan.learning_path, learning.display().to_string());
    assert_eq!(plan.health_report_path, report.display().to_string());
    let o = &plan.overrides;
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS"], "0.140");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN"], "0.050");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_ALPHA"], "0.280");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_TTL_SECS"], "518400");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_HALF_LIFE_SECS"], "64800");
}

#[test]
fn autotune_plan_watch_medium_confidence() {
    let cli = test_cli();
    let p = std::path::PathBuf::from("/tmp/x.json");
    let summary = RouteHealthSummary {
        entries: 5,
        overall: "watch",
        average_score: 0.6,
        healthy: 4,
        watch: 1,
        ..Default::default()
    };
    let plan = build_route_autotune_plan(&cli, &p, &p, &summary);
    assert_eq!(plan.confidence, "medium");
    assert_eq!(plan.reasons, vec!["watch_routes_detected".to_string()]);
    let o = &plan.overrides;
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS"], "0.080");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN"], "0.040");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_ALPHA"], "0.240");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_TTL_SECS"], "604800");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_HALF_LIFE_SECS"], "79200");
}

#[test]
fn autotune_plan_watch_ratio_high_bias() {
    let cli = test_cli();
    let p = std::path::PathBuf::from("/tmp/x.json");
    let summary = RouteHealthSummary {
        entries: 2,
        overall: "watch",
        average_score: 0.6,
        healthy: 1,
        watch: 1,
        ..Default::default()
    };
    let plan = build_route_autotune_plan(&cli, &p, &p, &summary);
    assert_eq!(
        plan.overrides["HERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS"],
        "0.110"
    );
}

#[test]
fn autotune_plan_healthy_high_confidence() {
    let cli = test_cli();
    let p = std::path::PathBuf::from("/tmp/x.json");
    let summary = RouteHealthSummary {
        entries: 12,
        overall: "healthy",
        average_score: 0.8,
        healthy: 12,
        ..Default::default()
    };
    let plan = build_route_autotune_plan(&cli, &p, &p, &summary);
    assert_eq!(plan.confidence, "high");
    assert_eq!(
        plan.reasons,
        vec![
            "routes_healthy".to_string(),
            "average_health_high".to_string()
        ]
    );
    let o = &plan.overrides;
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS"], "0.060");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN"], "0.030");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_ALPHA"], "0.200");
    assert_eq!(o["HERMES_SMART_ROUTING_LEARNING_HALF_LIFE_SECS"], "86400");
    assert_eq!(plan.summary, serde_json::json!(summary));
}

#[test]
fn autotune_plan_no_routes() {
    let cli = test_cli();
    let p = std::path::PathBuf::from("/tmp/x.json");
    let summary = RouteHealthSummary {
        overall: "unknown",
        ..Default::default()
    };
    let plan = build_route_autotune_plan(&cli, &p, &p, &summary);
    assert_eq!(plan.confidence, "low");
    assert_eq!(
        plan.reasons,
        vec![
            "low_evidence_sample".to_string(),
            "no_routes_learned".to_string(),
            "average_health_low".to_string()
        ]
    );
    assert_eq!(
        plan.overrides["HERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS"],
        "0.080"
    );
    assert_eq!(
        plan.overrides["HERMES_SMART_ROUTING_LEARNING_TTL_SECS"],
        "604800"
    );
}

fn assert_config_err_contains(err: AgentError, needle: &str) {
    assert!(
        matches!(&err, AgentError::Config(msg) if msg.contains(needle)),
        "expected Config error containing {needle:?}, got {err:?}"
    );
}

#[test]
fn run_route_learning_rejects_unknown_action() {
    let err = run_route_learning(test_cli(), Some("  Bogus ".to_string()), false)
        .expect_err("should fail");
    assert_config_err_contains(err, "route-learning: unsupported action 'bogus'");
}

#[test]
fn run_route_health_rejects_unknown_action() {
    let err =
        run_route_health(test_cli(), Some("nope".to_string()), true).expect_err("should fail");
    assert_config_err_contains(err, "route-health: unsupported action 'nope'");
}

#[test]
fn run_route_autotune_rejects_unknown_action() {
    let err = run_route_autotune(test_cli(), Some("WHAT".to_string()), false, false, false)
        .expect_err("should fail");
    assert_config_err_contains(err, "route-autotune: unsupported action 'what'");
}

#[test]
fn run_incident_pack_missing_snapshot_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("no-such-snapshot.json");
    let err = run_incident_pack(test_cli(), Some(missing.display().to_string()), None, false)
        .expect_err("should fail");
    assert_config_err_contains(err, "incident-pack snapshot not found");
}

#[test]
fn route_autotune_state_path_is_under_logs() {
    let cli = test_cli();
    let p = route_autotune_state_path_for_cli(&cli);
    assert!(p.ends_with(std::path::Path::new("logs").join("route-autotune.json")));
    assert_eq!(p.parent(), route_health_state_path_for_cli(&cli).parent());
}

fn cli_in_dir(dir: &std::path::Path) -> Cli {
    <Cli as clap::Parser>::try_parse_from(["reformed", "--config-dir", dir.to_str().unwrap()])
        .expect("parse cli")
}

fn write_learning_entry(cli: &Cli, success_rate: f64, latency_ms: f64, failures: u32) {
    let path = route_learning_state_path_for_cli(cli);
    ensure_parent_dir(&path).unwrap();
    let now_ms = jiff::Timestamp::now().as_millisecond();
    let body = serde_json::json!({
        "schema_version": 1,
        "saved_at_unix_ms": now_ms,
        "entries": {
            "openai/gpt": {
                "samples": 10,
                "updated_at_unix_ms": now_ms,
                "success_rate": success_rate,
                "avg_latency_ms": latency_ms,
                "consecutive_failures": failures,
            }
        }
    });
    std::fs::write(&path, body.to_string()).unwrap();
}

#[test]
fn route_learning_autotune_incident_pack_and_rotate_key_branches() {
    ensure_parent_dir(std::path::Path::new("bare-file.json")).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let cli = cli_in_dir(dir.path());

    // route-learning reset: missing file (human output), then existing file (human output)
    run_route_learning(cli.clone(), Some("reset".into()), false).unwrap();
    write_learning_entry(&cli, 0.95, 200.0, 0);
    run_route_learning(cli.clone(), Some("reset".into()), false).unwrap();

    // route-autotune overall tiers: healthy, watch, degraded, critical + apply + reset (present & absent)
    for (sr, lat, fails) in [
        (0.95, 200.0, 0),
        (0.65, 2500.0, 1),
        (0.56, 6000.0, 3),
        (0.50, 6000.0, 2),
    ] {
        write_learning_entry(&cli, sr, lat, fails);
        run_route_autotune(cli.clone(), Some("show".into()), false, false, false).unwrap();
    }
    run_route_autotune(cli.clone(), Some("apply".into()), true, false, false).unwrap();
    run_route_autotune(cli.clone(), Some("reset".into()), false, false, false).unwrap();
    run_route_autotune(cli.clone(), Some("reset".into()), false, false, false).unwrap();

    // remove_file error on autotune_env_path when it is a directory (lines 584-585).
    let env_path = route_autotune_env_path_for_cli(&cli);
    std::fs::create_dir_all(&env_path).unwrap();
    assert!(run_route_autotune(cli.clone(), Some("reset".into()), false, false, false).is_err());
    std::fs::remove_dir_all(&env_path).unwrap();

    // run_rotate_provenance_key on fresh dir (no existing key -> archived_path = None)
    run_rotate_provenance_key(cli.clone(), false).unwrap();

    // run_incident_pack with snapshot = None and json = false
    run_incident_pack(cli, None, None, false).unwrap();

    // Signing is best effort. Block key creation in a separate disposable profile.
    let profile = dir.path().join("unsigned");
    let cli = cli_in_dir(&profile);
    let key = provenance_key_path_for_cli(&cli);
    assert_eq!(key, profile.join("auth").join("provenance.key"));
    std::fs::create_dir_all(key).unwrap();
    let output = dir.path().join("unsigned.tar.gz");
    run_incident_pack(cli, None, Some(output.display().to_string()), false).unwrap();
    assert!(output.is_file());
    assert!(!provenance_sidecar_path_for_artifact(&output)
        .try_exists()
        .unwrap());
}
