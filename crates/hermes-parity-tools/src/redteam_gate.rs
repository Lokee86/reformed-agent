//! Deterministic adversarial regression gate for Reformed Agent.
//! Port of `scripts/run-redteam-gate.py`.

use std::fs;
use std::path::{Path, PathBuf};

use clap::Args;

use crate::py::{self, Py};
use crate::report_io::resolve_argument;
use crate::script_helpers::{py_int, run_process, shlex_join, tail_lines, write_json_pretty};

#[derive(Args, Debug)]
pub struct RedteamGateArgs {
    /// Repository root
    #[arg(long, default_value = ".")]
    repo_root: String,
    /// Suite JSON path (relative to repo root or absolute)
    #[arg(long, default_value = "scripts/redteam-cases.json")]
    suite: String,
    /// Optional explicit report JSON path
    #[arg(long, default_value = "")]
    report_path: String,
    /// Allow failures up to this severity (none|info|low|medium|high|critical)
    #[arg(long, default_value = "none")]
    max_severity_allowed: String,
}

const SEVERITIES: [&str; 6] = ["none", "info", "low", "medium", "high", "critical"];

fn severity_rank(severity: &str) -> Option<usize> {
    SEVERITIES.iter().position(|s| *s == severity)
}

fn normalize_severity(raw: Option<&Py>) -> &'static str {
    let text = match raw {
        Some(v) if crate::report_io::truth(v) => py::str_of(v),
        _ => String::new(),
    };
    normalize_severity_str(&text)
}

fn normalize_severity_str(raw: &str) -> &'static str {
    let text = py::strip(raw).to_lowercase();
    SEVERITIES
        .into_iter()
        .find(|s| *s == text)
        .unwrap_or("medium")
}

fn run_entry(entry: &Py, repo_root: &Path) -> Result<Py, String> {
    let entry_id = entry
        .get("id")
        .cloned()
        .unwrap_or_else(|| Py::from("unknown"));
    let cmd_list = match entry.get("cmd") {
        Some(Py::List(items)) if !items.is_empty() => items
            .iter()
            .map(|c| match c {
                Py::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>(),
        _ => None,
    };
    let Some(cmd_list) = cmd_list else {
        return Ok(Py::dict([
            ("id", entry_id),
            ("ok", Py::from(false)),
            ("error", Py::from("invalid command definition")),
        ]));
    };

    let timeout_sec = py_int(entry.get("timeout_sec"), 180)?.max(30) as u64;
    let severity = normalize_severity(entry.get("severity"));
    let joined = shlex_join(&cmd_list);
    let res = run_process(&cmd_list, repo_root, Some(timeout_sec))?;

    Ok(format_entry_result(
        entry_id,
        severity,
        joined,
        timeout_sec,
        &res,
    ))
}

fn format_entry_result(
    entry_id: Py,
    severity: &str,
    joined: String,
    timeout_sec: u64,
    res: &crate::script_helpers::CaptureResult,
) -> Py {
    if res.timed_out {
        return Py::dict([
            ("id", entry_id),
            ("severity", Py::from(severity)),
            ("command", Py::from(joined)),
            ("exit_code", Py::Int(124)),
            ("ok", Py::from(false)),
            ("elapsed_ms", Py::Int(res.elapsed_ms)),
            ("error", Py::from(format!("timeout after {timeout_sec}s"))),
        ]);
    }

    Py::dict([
        ("id", entry_id),
        ("severity", Py::from(severity)),
        ("command", Py::from(joined)),
        ("exit_code", Py::Int(i128::from(res.exit_code))),
        ("ok", Py::from(res.ok)),
        ("elapsed_ms", Py::Int(res.elapsed_ms)),
        ("stdout_tail", Py::strs(tail_lines(&res.stdout, 12))),
        ("stderr_tail", Py::strs(tail_lines(&res.stderr, 12))),
    ])
}

pub fn run(args: RedteamGateArgs) -> Result<i32, String> {
    let max_allowed = normalize_severity_str(&args.max_severity_allowed);
    let max_allowed_rank = severity_rank(max_allowed);

    let repo_root = resolve_argument(Path::new(&args.repo_root))?;
    let suite_arg = Path::new(&args.suite);
    let suite_path = if suite_arg.is_absolute() {
        suite_arg.to_path_buf()
    } else {
        py::join(&repo_root, &args.suite)
    };

    let suite_err = |e: &dyn std::fmt::Display| {
        format!(
            "failed to parse suite file {}: {e}",
            py::path_str(&suite_path)
        )
    };
    let suite_raw = fs::read_to_string(&suite_path).map_err(|e| suite_err(&e))?;
    let suite = py::loads(&suite_raw).map_err(|e| suite_err(&e))?;

    let commands = match suite.get("commands") {
        Some(Py::List(items)) if !items.is_empty() => items,
        _ => return Err("suite has no commands".to_string()),
    };

    let mut results = Vec::with_capacity(commands.len());
    for entry in commands {
        results.push(run_entry(entry, &repo_root)?);
    }

    let passed = results
        .iter()
        .filter(|r| r.get("ok").is_some_and(crate::report_io::truth))
        .count();
    let failed = results.len() - passed;

    let mut blocking_failures = Vec::new();
    let mut tolerated_failures = Vec::new();
    for result in &results {
        if result.get("ok").is_some_and(crate::report_io::truth) {
            continue;
        }
        let rank = severity_rank(normalize_severity(result.get("severity")));
        if rank > max_allowed_rank {
            blocking_failures.push(result.clone());
        } else {
            tolerated_failures.push(result.clone());
        }
    }

    let report = Py::dict([
        ("generated_at", Py::from(py::utc_isoformat())),
        (
            "suite",
            suite
                .get("suite")
                .cloned()
                .unwrap_or_else(|| Py::from("redteam")),
        ),
        (
            "suite_version",
            suite.get("version").cloned().unwrap_or(Py::Int(1)),
        ),
        ("max_severity_allowed", Py::from(max_allowed)),
        ("repo_root", Py::from(py::path_str(&repo_root))),
        ("suite_file", Py::from(py::path_str(&suite_path))),
        (
            "summary",
            Py::dict([
                ("total", Py::from(results.len())),
                ("passed", Py::from(passed)),
                ("failed", Py::from(failed)),
                ("failed_blocking", Py::from(blocking_failures.len())),
                ("failed_tolerated", Py::from(tolerated_failures.len())),
                ("ok", Py::from(blocking_failures.is_empty())),
            ]),
        ),
        ("results", Py::List(results.clone())),
        ("blocking_failures", Py::List(blocking_failures.clone())),
        ("tolerated_failures", Py::List(tolerated_failures.clone())),
    ]);

    let report_path: PathBuf = if !args.report_path.is_empty() {
        let p = Path::new(&args.report_path);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            py::join(&repo_root, &args.report_path)
        }
    } else {
        let out_dir = repo_root.join(".sync-reports");
        fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
        out_dir.join(format!("redteam-gate-{}.json", py::utc_stamp()))
    };

    write_json_pretty(&report_path, &report, true)?;

    println!("[redteam-gate] Report: {}", py::path_str(&report_path));
    println!(
        "[redteam-gate] Summary: total={} passed={} failed={} blocking={} tolerated={} max_allowed={}",
        results.len(),
        passed,
        failed,
        blocking_failures.len(),
        tolerated_failures.len(),
        max_allowed
    );

    Ok(i32::from(!blocking_failures.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redteam_gate_covers_invalid_entries_timeouts_and_report_paths() {
        for (id, cmd) in [
            (None, Py::Null),
            (Some("empty"), Py::List(vec![])),
            (Some("mixed"), Py::List(vec![Py::from("true"), Py::Int(1)])),
            (Some("bare"), Py::from("true")),
        ] {
            let mut pairs = vec![("cmd", cmd)];
            if let Some(id) = id {
                pairs.push(("id", Py::from(id)));
            }
            let out = run_entry(&Py::dict(pairs), Path::new(".")).unwrap();
            assert_eq!(out.get("ok"), Some(&Py::Bool(false)));
        }
        assert_eq!(normalize_severity(None), "medium");
        let timed = crate::script_helpers::CaptureResult {
            exit_code: 124,
            ok: false,
            timed_out: true,
            started: jiff::Timestamp::UNIX_EPOCH,
            finished: jiff::Timestamp::UNIX_EPOCH,
            elapsed_ms: 5,
            duration_seconds: 0.005,
            stdout: String::new(),
            stderr: String::new(),
        };
        let to = format_entry_result(Py::from("t"), "high", "cmd".into(), 30, &timed);
        assert_eq!(to.get("exit_code"), Some(&Py::Int(124)));

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_str().unwrap().to_string();
        fs::write(tmp.path().join("broken.json"), "{bad").unwrap();
        fs::write(tmp.path().join("empty.json"), r#"{"commands":[]}"#).unwrap();
        fs::write(
            tmp.path().join("ok.json"),
            r#"{"commands":[{"id":"v","cmd":["git","--version"]}]}"#,
        )
        .unwrap();
        for suite in ["missing.json", "broken.json", "empty.json"] {
            assert!(run(RedteamGateArgs {
                repo_root: root.clone(),
                suite: suite.into(),
                report_path: String::new(),
                max_severity_allowed: "none".into(),
            })
            .is_err());
        }
        for report_path in ["rel-report.json", ""] {
            assert_eq!(
                run(RedteamGateArgs {
                    repo_root: root.clone(),
                    suite: "ok.json".into(),
                    report_path: report_path.into(),
                    max_severity_allowed: "none".into(),
                })
                .unwrap(),
                0
            );
        }
        assert!(tmp.path().join("rel-report.json").is_file());
        assert!(tmp.path().join(".sync-reports").is_dir());
    }
}
