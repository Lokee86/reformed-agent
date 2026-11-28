use super::*;

use std::ffi::OsStr;
use std::process::Command;

fn in_isolated_runtime(test_name: &str, check: impl FnOnce()) {
    const CHILD_TEST: &str = "HERMES_POLICIES_COVERAGE_CHILD_TEST";

    let (_, module) = module_path!().split_once("::").expect("test module path");
    let test_name = format!("{module}::{test_name}");

    if std::env::var_os(CHILD_TEST).as_deref() == Some(OsStr::new(&test_name)) {
        let home = std::env::var_os("HERMES_HOME").expect("isolated Hermes home");
        assert!(objective_simulation_policy_path().starts_with(&home));
        check();
        return;
    }

    // Isolate path resolution without changing the environment of parallel tests.
    let sandbox = tempfile::tempdir().expect("temporary runtime directory");
    let mut child = Command::new(std::env::current_exe().expect("test executable")); // nosemgrep: rust.lang.security.current-exe.current-exe
    child
        .env_clear()
        .current_dir(sandbox.path())
        .args(["--exact", test_name.as_str(), "--nocapture"])
        .env(CHILD_TEST, &test_name);

    for key in [
        "HERMES_HOME",
        "HOME",
        "USERPROFILE",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "APPDATA",
        "LOCALAPPDATA",
    ] {
        child.env(key, sandbox.path());
    }

    for key in ["PATH", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "SystemRoot"] {
        if let Some(value) = std::env::var_os(key) {
            child.env(key, value);
        }
    }

    if let Some(pattern) = std::env::var_os("LLVM_PROFILE_FILE") {
        child.env(
            "LLVM_PROFILE_FILE",
            std::env::current_dir()
                .expect("test working directory")
                .join(pattern),
        );
    }

    let output = child.output().expect("run isolated policy test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "{test_name}: {}\n{stdout}\n{stderr}",
        output.status
    );
}

#[test]
fn simulation_and_ensemble_loaders_read_their_policy_files() {
    in_isolated_runtime(
        "simulation_and_ensemble_loaders_read_their_policy_files",
        || {
            let simulation = set_objective_simulation_mode("shadow").unwrap();
            let ensemble = set_objective_ensemble_mode("off").unwrap();

            assert_eq!(
                serde_json::to_value(load_objective_simulation_policy().unwrap()).unwrap(),
                serde_json::to_value(&simulation).unwrap()
            );
            assert_eq!(
                serde_json::to_value(load_objective_ensemble_policy().unwrap()).unwrap(),
                serde_json::to_value(ensemble).unwrap()
            );

            let simulation_path = objective_simulation_policy_path();
            std::fs::write(&simulation_path, b"{").unwrap();
            assert!(load_objective_simulation_policy().is_err());
            write_json_file(&simulation_path, &simulation).unwrap();

            std::fs::write(objective_ensemble_policy_path(), b"{").unwrap();
            assert!(load_objective_ensemble_policy().is_err());
        },
    );
}

fn old_ledger_timestamp(index: usize) -> String {
    format!("2000-01-01T00:{:02}:{:02}Z", index / 60, index % 60)
}

#[test]
fn learning_ledger_discards_oldest_entry_and_can_be_cleared() {
    in_isolated_runtime(
        "learning_ledger_discards_oldest_entry_and_can_be_cleared",
        || {
            let mut ledger = load_objective_learning_ledger().unwrap();
            let entry = ObjectiveLearningLedgerEntry {
                recorded_at: " \t ".to_owned(),
                objective_id: "coverage-objective".to_owned(),
                objective_state: "verified".to_owned(),
                decision: "retain evidence".to_owned(),
                evidence_files: Vec::new(),
                evidence_commands: Vec::new(),
                notes: String::new(),
            };
            ledger.entries = (0..512)
                .map(|index| ObjectiveLearningLedgerEntry {
                    recorded_at: old_ledger_timestamp(index),
                    ..entry.clone()
                })
                .collect();
            write_json_file(&objective_learning_ledger_path(), &ledger).unwrap();

            let updated = append_objective_learning_entry(entry).unwrap();
            assert_eq!(updated.entries.len(), 512);
            for (index, retained) in updated.entries[..511].iter().enumerate() {
                assert_eq!(retained.recorded_at, old_ledger_timestamp(index + 1));
            }
            assert!(updated.entries[511]
                .recorded_at
                .parse::<jiff::Timestamp>()
                .is_ok());
            assert_eq!(
                serde_json::to_value(load_objective_learning_ledger().unwrap()).unwrap(),
                serde_json::to_value(updated).unwrap()
            );

            let cleared = clear_objective_learning_ledger().unwrap();
            assert!(cleared.entries.is_empty());
            assert_eq!(
                serde_json::to_value(load_objective_learning_ledger().unwrap()).unwrap(),
                serde_json::to_value(cleared).unwrap()
            );
        },
    );
}

#[test]
fn dag_requires_a_contract_and_gates_trading_work_on_shadow_verification() {
    in_isolated_runtime(
        "dag_requires_a_contract_and_gates_trading_work_on_shadow_verification",
        || {
            assert!(matches!(
                build_objective_dag_from_contract(),
                Err(AgentError::Config(message))
                    if message == "objective contract is not initialized; run `/objective <text>` first"
            ));

            let contract = upsert_objective_contract("Require a shadow check before promotion", true)
                .unwrap();

            let dag = build_objective_dag_from_contract().unwrap();
            assert_eq!(dag.objective_id, contract.id);
            assert_eq!(dag.auto_resume_checkpoint, "discover");
            assert_eq!(
                dag.nodes
                    .iter()
                    .map(|node| node.id.as_str())
                    .collect::<Vec<_>>(),
                ["discover", "design", "implement", "verify", "shadow"]
            );
            let shadow = dag.nodes.last().unwrap();
            assert_eq!(shadow.title, "Shadow/simulator gate before promotion");
            assert_eq!(shadow.status, "pending");
            assert_eq!(shadow.depends_on.as_slice(), &["verify"]);
            assert_eq!(shadow.rollback, "reduce_exposure_and_rerun");
            assert_eq!(
                serde_json::to_value(load_objective_dag().unwrap()).unwrap(),
                serde_json::to_value(dag).unwrap()
            );
        },
    );
}

#[test]
fn eval_trend_retains_the_latest_512_samples() {
    in_isolated_runtime("eval_trend_retains_the_latest_512_samples", || {
        let mut trend = load_objective_eval_trend().unwrap();
        trend.samples = (0..512)
            .map(|index| ObjectiveEvalSample {
                recorded_at: old_ledger_timestamp(index),
                objective_id: format!("existing-{index}"),
                objective_state: "pending".to_owned(),
                score: score_for_objective_state("pending"),
                note: String::new(),
            })
            .collect();
        write_json_file(&objective_eval_trend_path(), &trend).unwrap();

        let updated =
            append_objective_eval_sample(" new-objective ", " verified ", " checked ").unwrap();
        assert_eq!(updated.samples.len(), 512);
        for (index, sample) in updated.samples[..511].iter().enumerate() {
            assert_eq!(sample.objective_id, format!("existing-{}", index + 1));
        }
        let newest = &updated.samples[511];
        assert_eq!(newest.objective_id, "new-objective");
        assert_eq!(newest.objective_state, "verified");
        assert_eq!(newest.note, "checked");
        assert_eq!(
            serde_json::to_value(load_objective_eval_trend().unwrap()).unwrap(),
            serde_json::to_value(updated).unwrap()
        );
    });
}

#[test]
fn unrecognized_subagent_role_gets_persisted_default_budget_floors() {
    in_isolated_runtime(
        "unrecognized_subagent_role_gets_persisted_default_budget_floors",
        || {
            let path = subagent_registry_path();
            let mut registry = load_subagent_registry().unwrap();
            registry.profiles = vec![SubagentRoleProfile {
                role: " Coverage Custom Role ".to_owned(),
                purpose: "Read the fixture".to_owned(),
                skill_affinity: Vec::new(),
                escalation_target: "coder".to_owned(),
                budget: SubagentBudgetPolicy {
                    max_turns: 1,
                    max_tool_calls: 2,
                    max_tokens: 3,
                },
            }];
            let old_timestamp = old_ledger_timestamp(0);
            registry.updated_at.clone_from(&old_timestamp);
            write_json_file(&path, &registry).unwrap();

            let repaired = load_subagent_registry().unwrap();
            let profile = &repaired.profiles[0];
            assert_eq!(profile.role, " Coverage Custom Role ");
            assert_eq!(profile.budget.max_turns, 48);
            assert_eq!(profile.budget.max_tool_calls, 120);
            assert_eq!(profile.budget.max_tokens, 180_000);
            assert_ne!(repaired.updated_at, old_timestamp);

            let mut persisted: SubagentRegistry = read_json_file(&path).unwrap();
            assert_eq!(
                serde_json::to_value(&persisted).unwrap(),
                serde_json::to_value(repaired).unwrap()
            );
            persisted.updated_at.clone_from(&old_timestamp);
            write_json_file(&path, &persisted).unwrap();
            assert_eq!(load_subagent_registry().unwrap().updated_at, old_timestamp);
        },
    );
}

#[test]
fn contextlattice_fills_empty_fields_and_normalizes_retrieval_mode() {
    in_isolated_runtime(
        "contextlattice_fills_empty_fields_and_normalizes_retrieval_mode",
        || {
            let defaults = ContextLatticePolicy::default();
            let mut input = load_contextlattice_policy().unwrap();
            input.checkpoint_write_policy.clear();
            input.shared_topic_taxonomy.clear();
            input.deep_retry_budget_secs.clear();
            input.regular_retry_budget_secs.clear();
            input.summary_sink_order.clear();
            input.preferred_retrieval_mode = " \t ".to_owned();

            let restored = set_contextlattice_policy(input).unwrap();
            assert_eq!(
                restored.checkpoint_write_policy,
                defaults.checkpoint_write_policy
            );
            assert_eq!(
                restored.shared_topic_taxonomy,
                defaults.shared_topic_taxonomy
            );
            assert_eq!(
                restored.deep_retry_budget_secs,
                defaults.deep_retry_budget_secs
            );
            assert_eq!(
                restored.regular_retry_budget_secs,
                defaults.regular_retry_budget_secs
            );
            assert_eq!(restored.summary_sink_order, defaults.summary_sink_order);
            assert_eq!(
                restored.preferred_retrieval_mode,
                defaults.preferred_retrieval_mode
            );
            assert_eq!(
                serde_json::to_value(load_contextlattice_policy().unwrap()).unwrap(),
                serde_json::to_value(restored).unwrap()
            );

            for (mode, expected) in [(" FaSt ", "fast"), (" unrecognized-mode ", "deep")] {
                let mut input = load_contextlattice_policy().unwrap();
                input.preferred_retrieval_mode = mode.to_owned();
                assert_eq!(
                    set_contextlattice_policy(input)
                        .unwrap()
                        .preferred_retrieval_mode,
                    expected
                );
                assert_eq!(
                    load_contextlattice_policy()
                        .unwrap()
                        .preferred_retrieval_mode,
                    expected
                );
            }
        },
    );
}
