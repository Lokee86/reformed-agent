#[path = "support/isolated_hermes.rs"]
mod support;

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

async fn run(sandbox: &Path, args: &[&str]) -> Output {
    tokio::time::timeout(
        Duration::from_secs(15),
        support::isolated_hermes(sandbox).args(args).output(),
    )
    .await
    .expect("route command finishes")
    .expect("run route command")
}

fn stdout(output: &Output) -> &str {
    assert!(
        output.status.success(),
        "failed route command: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout).unwrap()
}

fn stats(samples: u32, success: f64, latency_ms: u32, failures: u32, updated_at_ms: i64) -> Value {
    json!({
        "samples": samples,
        "success_rate": success,
        "avg_latency_ms": latency_ms,
        "consecutive_failures": failures,
        "updated_at_unix_ms": updated_at_ms,
    })
}

#[tokio::test]
async fn cli_route_health_reports_the_worst_remaining_tier() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let learning = home.join("hermes/logs/route-learning.json");
    fs::create_dir_all(learning.parent().unwrap()).unwrap();
    let mut evidence = json!({
        "schema_version": 1,
        "saved_at_unix_ms": 0,
        "entries": {},
    });

    for (tier, sample) in [
        ("healthy", stats(20, 1.0, 150, 0, 0)),
        ("watch", stats(20, 0.85, 3500, 2, 0)),
        ("degraded", stats(20, 0.66, 4200, 3, 0)),
    ] {
        evidence["entries"][tier] = sample;
        fs::write(&learning, evidence.to_string()).unwrap();
        let report = run(home, &["route-health", "show", "--json"]).await;
        let report: Value = serde_json::from_str(stdout(&report)).unwrap();
        assert_eq!(report["summary"]["overall"], tier);
        assert_eq!(report["summary"][tier], 1);
        assert_eq!(
            report["summary"]["entries"],
            evidence["entries"].as_object().unwrap().len()
        );
    }
}

/// The route artefacts under one isolated CLI home.
struct RouteFiles<'a> {
    home: &'a Path,
    learning: PathBuf,
    health: PathBuf,
    autotune: PathBuf,
    overrides: PathBuf,
}

/// Strict autotuning refuses 4 usable routes; then a fifth is learned.
async fn assert_autotune_needs_five_routes(files: &RouteFiles<'_>) {
    let home = files.home;
    assert!(stdout(&run(home, &["route-learning"]).await).contains("(no learned routes yet)"));

    let now_ms = jiff::Timestamp::now().as_millisecond();
    tokio::fs::create_dir_all(files.learning.parent().unwrap())
        .await
        .unwrap();
    let mut evidence = json!({
        "schema_version": 1,
        "saved_at_unix_ms": now_ms,
        "entries": {
            "fixture-fastest": stats(20, 1.0, 150, 0, 0),
            "fixture-watch": stats(20, 0.85, 3500, 2, 0),
            "fixture-degraded": stats(20, 0.66, 4200, 3, 0),
            "fixture-critical": stats(20, 0.35, 7000, 5, 0),
            "fixture-expired": stats(20, 1.0, 10, 0, now_ms - 8 * 24 * 60 * 60 * 1000),
            "fixture-empty": stats(0, 0.0, 0, 0, 0),
        },
    });
    tokio::fs::write(&files.learning, evidence.to_string())
        .await
        .unwrap();
    let denied = run(home, &["route-autotune", "apply", "--strict"]).await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("requires at least 5 learned routes"));
    assert!(!files.autotune.exists());
    assert!(!files.overrides.exists());
    evidence["entries"]["fixture-fast"] = stats(20, 0.99, 300, 0, 0);
    tokio::fs::write(&files.learning, evidence.to_string())
        .await
        .unwrap();
}

/// Lists the usable routes and returns the learned settings before autotuning.
async fn learned_baseline(home: &Path) -> Value {
    let list = run(home, &["route-learning", "list"]).await;
    let text = stdout(&list);
    assert!(text.contains("entries=5"));
    assert!(text.contains("fixture-fastest"));
    assert!(!text.contains("fixture-expired"));
    assert!(!text.contains("fixture-empty"));
    let baseline = run(home, &["route-learning", "show", "--json"]).await;
    serde_json::from_str(stdout(&baseline)).unwrap()
}

/// Ranks the routes by health, saves the report and returns it.
async fn assert_route_health_report(files: &RouteFiles<'_>) -> Value {
    let report = run(files.home, &["route-health", "show", "--json"]).await;
    let report: Value = serde_json::from_str(stdout(&report)).unwrap();
    assert_eq!(report["summary"]["overall"], "critical");
    for (tier, count) in [
        ("healthy", 2),
        ("watch", 1),
        ("degraded", 1),
        ("critical", 1),
    ] {
        assert_eq!(report["summary"][tier], count, "{tier}");
    }
    let entries = report["entries"].as_array().unwrap();
    let ranking: Vec<_> = entries
        .iter()
        .map(|row| row["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        ranking,
        [
            "fixture-fastest",
            "fixture-fast",
            "fixture-watch",
            "fixture-degraded",
            "fixture-critical"
        ]
    );
    assert_eq!(
        entries[4]["reasons"],
        json!([
            "low_success_rate",
            "failure_streak_critical",
            "high_latency"
        ])
    );
    let saved: Value =
        serde_json::from_slice(&tokio::fs::read(&files.health).await.unwrap()).unwrap();
    assert_eq!(saved, report);
    let text = run(files.home, &["route-health", "show"]).await;
    assert!(stdout(&text).contains("Overall=critical entries=5"));
    report
}

/// The `/qos` slash commands report the same health and only plan autotuning.
async fn assert_qos_reports(files: &RouteFiles<'_>, report: &Value) {
    let slash = run(files.home, &["--oneshot", "/qos health"]).await;
    let slash_health: Value = serde_json::from_str(stdout(&slash)).unwrap();
    assert_eq!(slash_health["summary"], report["summary"]);
    assert_eq!(slash_health["entries"], report["entries"]);

    let slash = run(files.home, &["--oneshot", "/qos autotune"]).await;
    let slash_plan: Value = serde_json::from_str(stdout(&slash)).unwrap();
    assert_eq!(slash_plan["action"], "plan");
    assert_eq!(slash_plan["applied"], false);
    assert_eq!(slash_plan["plan"]["confidence"], "medium");
    assert!(!files.overrides.exists());
}

/// Plans, then applies, an autotune whose overrides the learned settings load; returns it.
async fn assert_autotune_applies(files: &RouteFiles<'_>, baseline: &Value) -> Value {
    let home = files.home;
    let plan = run(home, &["route-autotune", "plan"]).await;
    assert!(stdout(&plan).contains("confidence=medium applied=no"));
    assert!(files.autotune.is_file());
    assert!(!files.overrides.exists());
    let apply = run(home, &["route-autotune", "apply", "--strict", "--json"]).await;
    let apply: Value = serde_json::from_str(stdout(&apply)).unwrap();
    assert_eq!(apply["applied"], true);
    assert_eq!(apply["plan"]["reasons"][0], "critical_routes_detected");
    let saved_plan: Value =
        serde_json::from_slice(&tokio::fs::read(&files.autotune).await.unwrap()).unwrap();
    assert_eq!(saved_plan, apply["plan"]);
    assert!(files.overrides.is_file());
    let settings = apply["plan"]["overrides"].as_object().unwrap();
    assert_eq!(settings.len(), 5);
    let loaded = run(home, &["route-learning", "show", "--json"]).await;
    let loaded: Value = serde_json::from_str(stdout(&loaded)).unwrap();
    for (field, setting) in [
        ("ttl_secs", "TTL_SECS"),
        ("half_life_secs", "HALF_LIFE_SECS"),
    ] {
        let key = format!("HERMES_SMART_ROUTING_LEARNING_{setting}");
        let value = settings[&key].as_str().unwrap().parse::<i64>().unwrap();
        assert_eq!(loaded[field], value, "{field}");
        assert_ne!(loaded[field], baseline[field], "{field}");
    }
    apply
}

/// Clearing the autotune restores the baseline, and `/qos autotune apply` reapplies it.
async fn assert_autotune_clears_and_reapplies(
    files: &RouteFiles<'_>,
    baseline: &Value,
    apply: &Value,
) {
    let home = files.home;
    let removed = run(home, &["route-autotune", "clear", "--json"]).await;
    let removed: Value = serde_json::from_str(stdout(&removed)).unwrap();
    assert_eq!(removed["ok"], true);
    assert!(!files.autotune.exists());
    assert!(!files.overrides.exists());
    let restored = run(home, &["route-learning", "show", "--json"]).await;
    let restored: Value = serde_json::from_str(stdout(&restored)).unwrap();
    for field in ["ttl_secs", "half_life_secs"] {
        assert_eq!(restored[field], baseline[field], "{field}");
    }

    let slash = run(home, &["--oneshot", "/qos autotune wrong"]).await;
    assert!(stdout(&slash).contains("Usage: /qos autotune [plan|apply]"));
    assert!(!files.autotune.exists());
    let slash = run(home, &["--oneshot", "/qos autotune apply"]).await;
    let slash_apply: Value = serde_json::from_str(stdout(&slash)).unwrap();
    assert_eq!(slash_apply["action"], "apply");
    assert_eq!(slash_apply["applied"], true);
    assert_eq!(slash_apply["plan"]["overrides"], apply["plan"]["overrides"]);
    assert!(files.overrides.is_file());
}

#[tokio::test]
async fn cli_reports_route_health_and_round_trips_autotune_artifacts() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let logs = home.join("hermes").join("logs");
    let files = RouteFiles {
        home,
        learning: logs.join("route-learning.json"),
        health: logs.join("route-health.json"),
        autotune: logs.join("route-autotune.json"),
        overrides: logs.join("route-autotune.env"),
    };
    assert_autotune_needs_five_routes(&files).await;
    let baseline = learned_baseline(home).await;
    let report = assert_route_health_report(&files).await;
    assert_qos_reports(&files, &report).await;
    let apply = assert_autotune_applies(&files, &baseline).await;
    assert_autotune_clears_and_reapplies(&files, &baseline, &apply).await;

    assert!(stdout(&run(home, &["route-health", "reset"]).await).contains("report cleared"));
    assert!(!files.health.exists());
    let cleared = run(home, &["route-learning", "clear", "--json"]).await;
    let cleared: Value = serde_json::from_str(stdout(&cleared)).unwrap();
    assert_eq!(cleared["ok"], true);
    assert!(!files.learning.exists());
}

#[tokio::test]
async fn cli_reports_empty_routes_and_clears_only_the_requested_artifacts() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let logs = home.join("hermes").join("logs");
    let health = logs.join("route-health.json");
    let autotune = logs.join("route-autotune.json");
    let overrides = logs.join("route-autotune.env");

    let report = run(home, &["route-health"]).await;
    assert!(stdout(&report).contains("Overall=unknown entries=0"));
    assert!(stdout(&report).contains("(no routes learned yet)"));
    let saved: Value = serde_json::from_slice(&fs::read(&health).unwrap()).unwrap();
    assert_eq!(saved["entries"], json!([]));

    let apply = run(home, &["route-autotune", "apply"]).await;
    assert!(stdout(&apply).contains("Overall=unknown entries=0"));
    assert!(stdout(&apply).contains("confidence=low applied=yes"));
    assert!(stdout(&apply).contains(&format!("Applied overrides file: {}", overrides.display())));
    assert!(autotune.is_file());
    assert!(overrides.is_file());

    for _ in 0..2 {
        let cleared = run(home, &["route-health", "clear", "--json"]).await;
        let cleared: Value = serde_json::from_str(stdout(&cleared)).unwrap();
        assert_eq!(cleared["ok"], true);
        assert_eq!(cleared["path"], health.to_string_lossy().as_ref());
        assert!(!health.exists());
        assert!(autotune.is_file());
        assert!(overrides.is_file());
    }

    stdout(&run(home, &["route-health"]).await);
    let stored_health = fs::read(&health).unwrap();
    let cleared = run(home, &["route-autotune", "clear"]).await;
    assert!(stdout(&cleared).contains("Route-autotune artifacts cleared."));
    assert!(!autotune.exists());
    assert!(!overrides.exists());
    assert_eq!(fs::read(&health).unwrap(), stored_health);
}

#[tokio::test]
async fn cli_reports_route_artifact_collisions_and_preserves_the_directory() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let logs = home.join("hermes").join("logs");

    for (command, action, file, operation) in [
        ("route-health", "show", "route-health.json", "write"),
        ("route-autotune", "plan", "route-autotune.json", "write"),
        ("route-learning", "show", "route-learning.json", "read"),
    ] {
        let artifact = logs.join(file);
        fs::create_dir_all(&artifact).unwrap();
        for (action, operation) in [(action, operation), ("clear", "remove")] {
            let output = run(home, &[command, action]).await;
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{command} {action}");
            assert!(
                error.contains(&format!("{operation} {}", artifact.display())),
                "{command} {action}: {error}"
            );
            assert!(artifact.is_dir(), "preserve {file}");
        }
        fs::remove_dir(&artifact).unwrap();
    }
}
