#![cfg(unix)]
//! Count fields read as Python's `int()` did in the retired gate scripts:
//! a missing key takes the default, but null, a list or "3.5" stops the run.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};

fn run_cli(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes-parity-tools"))
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap()
}

fn assert_int_error(output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(message), "{stderr}");
}

const BAD_STRING: &str = "invalid literal for int() with base 10: '3.5'";
const NONE: &str =
    "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'";
const LIST: &str =
    "int() argument must be a string, a bytes-like object or a real number, not 'list'";

#[test]
fn chaos_compare_rejects_counts_python_int_rejects() {
    let tmp = tempfile::tempdir().unwrap();
    let report = |attempts: Value| {
        json!({"passed": true, "scenario_runs": [
            {"scenario": "s1", "actual": {"attempts": attempts, "outcome": "success"}}
        ]})
        .to_string()
    };
    fs::write(tmp.path().join("base.json"), report(json!(1))).unwrap();
    let compare = || {
        run_cli(
            tmp.path(),
            &[
                "compare-adapter-chaos-reports",
                "--baseline",
                "base.json",
                "--current",
                "cur.json",
                "--json",
            ],
        )
    };
    for (attempts, message) in [(json!("3.5"), BAD_STRING), (Value::Null, NONE)] {
        fs::write(tmp.path().join("cur.json"), report(attempts)).unwrap();
        assert_int_error(&compare(), message);
    }

    fs::write(tmp.path().join("cur.json"), report(json!(" +2 "))).unwrap();
    let parsed = compare();
    assert_eq!(parsed.status.code(), Some(1), "{parsed:?}");
    let parsed: Value = serde_json::from_slice(&parsed.stdout).unwrap();
    assert_eq!(parsed["regressions"][0]["type"], "attempts_regression");
    assert_eq!(parsed["regressions"][0]["current"], 2);
}

#[test]
fn chaos_harness_rejects_a_list_count() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("reporter.sh"),
        r#"printf '%s\n' 'adapter chaos harness results: [{"scenario":"s1","actual":{"attempts":1,"fallback_calls":[1],"outcome":"success"}}]'"#,
    )
    .unwrap();
    let result = run_cli(
        tmp.path(),
        &[
            "run-adapter-chaos-harness",
            "--command",
            "/bin/sh ./reporter.sh",
            "--output",
            "harness.json",
        ],
    );
    assert_int_error(&result, LIST);
    assert!(!tmp.path().join("harness.json").exists());
}

#[test]
fn redteam_gate_rejects_a_fractional_or_null_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let suite = tmp.path().join("suite.json");
    for (timeout, message) in [(json!("3.5"), BAD_STRING), (Value::Null, NONE)] {
        fs::write(
            &suite,
            json!({"commands": [{"id": "case", "cmd": ["true"], "timeout_sec": timeout}]})
                .to_string(),
        )
        .unwrap();
        let result = run_cli(
            tmp.path(),
            &[
                "run-redteam-gate",
                "--repo-root",
                ".",
                "--suite",
                "suite.json",
                "--report-path",
                "redteam.json",
            ],
        );
        assert_int_error(&result, message);
        assert!(!tmp.path().join("redteam.json").exists());
    }
}

#[test]
fn readme_sync_status_reads_falsy_counts_as_zero_and_rejects_bad_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".sync-reports")).unwrap();
    fs::create_dir_all(root.join("docs/parity")).unwrap();
    fs::write(
        root.join(".sync-reports/upstream-sync-20260101.txt"),
        "upstream_sha: abc123\npending_commits:\n",
    )
    .unwrap();
    let readme = "# Demo\n";
    let generate = |pending: Value, ported: Value| {
        fs::write(root.join("README.md"), readme).unwrap();
        fs::write(
            root.join("docs/parity/upstream-missing-queue.json"),
            json!({"summary": {"by_disposition": {
                "pending": pending, "ported": ported, "superseded": false
            }}})
            .to_string(),
        )
        .unwrap();
        run_cli(root, &["generate-readme-sync-status", "--repo-root", "."])
    };

    let written = generate(Value::Null, json!(""));
    assert_eq!(written.status.code(), Some(0), "{written:?}");
    let text = fs::read_to_string(root.join("README.md")).unwrap();
    assert!(
        text.contains("pending `0`, ported `0`, superseded `0`"),
        "{text}"
    );

    for (pending, ported, message) in [
        (json!("3.5"), json!(1), BAD_STRING),
        (json!(1), json!([1]), LIST),
    ] {
        assert_int_error(&generate(pending, ported), message);
        assert_eq!(fs::read_to_string(root.join("README.md")).unwrap(), readme);
    }
}

#[test]
fn performance_autopilot_reads_falsy_queue_counts_as_zero_and_rejects_bad_ones() {
    for (pending, outcome) in [
        (Value::Null, Ok(&["PERF_STABLE"][..])),
        (json!([]), Ok(&["PERF_STABLE"][..])),
        (json!(" 12 "), Ok(&["CONTEXTLATTICE_QUEUE_PRESSURE"][..])),
        (json!("3.5"), Err(BAD_STRING)),
        (json!([1]), Err(LIST)),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let telemetry = json!({
            "health": {"ok": true},
            "context_pack": {"retrieval": {"source_counts": {"fixture": 1}}},
            "status": {"queue": {"pendingTotal": pending}}
        });
        let command = format!("printf '%s' '{telemetry}'");
        let result = run_cli(
            tmp.path(),
            &[
                "run-performance-autopilot",
                "--hotpath-cmd",
                "true",
                "--eval-cmd",
                "true",
                "--mcp-cmd",
                "true",
                "--contextlattice-cmd",
                &command,
                "--json",
            ],
        );
        match outcome {
            Ok(expected) => {
                assert_eq!(result.status.code(), Some(0), "{result:?}");
                let report: Value = serde_json::from_slice(&result.stdout).unwrap();
                let ids: Vec<_> = report["recommendations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|entry| entry["id"].as_str().unwrap())
                    .collect();
                assert_eq!(ids, expected);
            }
            Err(message) => assert_int_error(&result, message),
        }
    }
}
