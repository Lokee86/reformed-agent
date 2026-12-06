//! Whether the sync finished, against the loop: once it has, nothing that
//! fails after it sends the row back to `pending`; until it has, the row
//! is retried. Uses the fake `bash` of `tests/fixtures/worker-loop.json`.

use std::time::Duration;

use rusqlite::Connection;

use crate::worker::run_worker;
use crate::worker_git_tests::{case, repository, work};
use crate::worker_loop_tests::{config, prepare};

/// What one delivery left: the row's status, attempts and error, how many
/// times the sync ran, and the outcome each hook run was given.
struct Left {
    status: String,
    attempts: i64,
    error: String,
    syncs: usize,
    hooks: Vec<String>,
}

/// Runs one delivery with `after`, the settings, the sync's plans and the
/// `gh` plan, with `missing` (`git` or `cargo`) not found, and the sync and
/// the hook limited to 2 s.
fn one_delivery(after: &str, settings: &str, plans: &str, gh: &str, missing: &str) -> Left {
    let case = case(&format!(
        r#"{{"events": [{{"delivery_id": "d-1", "after": "{after}"}}], "settings": {{{settings}}},
            "bash": {{{plans}}}{gh}}}"#
    ));
    let root = repository();
    let mut work = work(root.path(), &case);
    let queue = prepare(&work, &case);
    match missing {
        "git" => work.tools.git = work.bin().join("no-such-git"),
        "cargo" => work.tools.cargo = work.bin().join("no-such-cargo"),
        _ => {}
    }
    let mut config = config(root.path(), &case);
    config.sync.timeout = Duration::from_secs(2);
    config.hook_timeout = Duration::from_secs(2);
    run_worker(&work.tools, &config, &queue, true).unwrap();
    let conn = Connection::open(work.dir.path().join("queue.db")).unwrap();
    let (status, attempts, error) = conn
        .query_row(
            "SELECT status, attempts, last_error FROM queue_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let log = work.log();
    Left {
        status,
        attempts,
        error,
        syncs: log
            .iter()
            .filter(|e| e[0] == "bash" && e[2] != "-lc")
            .count(),
        hooks: log
            .iter()
            .filter(|e| e[0] == "hook")
            .map(|e| e[6].clone())
            .collect(),
    }
}

/// (h) Once the sync has finished (exit 0, or a `conflict` or
/// `risk_blocked` report), nothing that fails after it sends the row back
/// to `pending`: the sync, which publishes on each run, runs once, and the
/// row ends with the sync's own status.
#[test]
fn a_finished_sync_ends_its_row_whatever_fails_after_it() {
    let ok = r#""report": "status: ok\n", "named": true"#;
    let conflict = r#""report": "status: conflict\n", "named": true, "code": 1"#;
    let risk = r#""report": "status: ok\nrisk_gate_status: blocked\n", "named": true, "code": 3"#;
    let bad = r#"{"hex": "ff0a"}"#;
    let hook = r#""assist_cmd": "notify""#;
    let upkeep = r#""assist_cmd": "notify", "disable_upkeep_commit_queue": false, "upkeep_commit_max_per_event": 3"#;
    let drift = r#""assist_cmd": "notify", "disable_parity_drift_check": false"#;
    let global = r#""assist_cmd": "notify", "disable_global_parity_check": false, "global_parity_max_queue_commits": 2"#;
    let bad_gh = r#", "gh": {"stdout": {"hex": "ff0a"}, "code": 0}"#;
    let good_gh = r#", "gh": {"stdout": "https://x/issues/9\n", "code": 0}"#;
    let clean = "ok; cli_drift=none; global_drift=none; upkeep_created=0";
    let gh_error = "check_error=gh issue: output is not UTF-8";
    let not_utf8 =
        "check_error=report upstream-sync-1.txt: invalid utf-8 sequence of 1 bytes from index 0";
    // What fails, the pushed commit, settings, sync plan, gh, a missing
    // tool, then the row's status, the start of its note and the hooks.
    let table = [
        (
            "stdout not UTF-8",
            "upkeep",
            hook,
            format!("{ok}, \"stdout\": {bad}"),
            "",
            "",
            "done",
            clean.to_string(),
            vec![],
        ),
        (
            "stderr not UTF-8",
            "upkeep",
            hook,
            format!("{ok}, \"stderr\": {bad}"),
            "",
            "",
            "done",
            clean.to_string(),
            vec![],
        ),
        (
            "output held open past the limit",
            "upkeep",
            hook,
            format!("{ok}, \"code\": \"hold\""),
            "",
            "",
            "done",
            clean.to_string(),
            vec![],
        ),
        (
            "report not UTF-8, the checks still run",
            "upkeep",
            upkeep,
            format!("\"report\": {bad}, \"named\": true"),
            good_gh,
            "",
            "done",
            format!("unknown; cli_drift=none; global_drift=none; upkeep_created=3; {not_utf8}"),
            vec![],
        ),
        (
            "upkeep check",
            "upkeep",
            upkeep,
            ok.to_string(),
            bad_gh,
            "",
            "done",
            format!("ok; {gh_error}"),
            vec![],
        ),
        (
            "pushed commit check",
            "upkeep",
            hook,
            ok.to_string(),
            "",
            "git",
            "done",
            "ok; check_error=no-such-git rev-parse: not started".to_string(),
            vec![],
        ),
        (
            "CLI drift check",
            "no-such-ref",
            drift,
            ok.to_string(),
            bad_gh,
            "",
            "done",
            format!("ok; {gh_error}"),
            vec![],
        ),
        (
            "global parity check",
            "no-such-ref",
            global,
            ok.to_string(),
            good_gh,
            "cargo",
            "done",
            "ok; check_error=no-such-cargo run: not started".to_string(),
            vec![],
        ),
        (
            "upkeep check after a conflict",
            "upkeep",
            upkeep,
            conflict.to_string(),
            bad_gh,
            "",
            "conflict",
            format!("conflict; {gh_error}"),
            vec!["conflict"],
        ),
        (
            "upkeep check after a risk block",
            "upkeep",
            upkeep,
            risk.to_string(),
            bad_gh,
            "",
            "risk_blocked",
            format!("risk_blocked; {gh_error}"),
            vec!["risk_blocked"],
        ),
        (
            "stdout not UTF-8 after a conflict",
            "upkeep",
            hook,
            format!("{conflict}, \"stdout\": {bad}"),
            "",
            "",
            "conflict",
            "conflict; upkeep_created=0".to_string(),
            vec!["conflict"],
        ),
        (
            "hook fails",
            "upkeep",
            r#""assist_cmd": "bad""#,
            conflict.to_string(),
            "",
            "",
            "conflict",
            "conflict; upkeep_created=0".to_string(),
            vec!["conflict"],
        ),
        (
            "hook past its limit",
            "upkeep",
            r#""assist_cmd": "hang""#,
            conflict.to_string(),
            "",
            "",
            "conflict",
            "conflict; upkeep_created=0".to_string(),
            vec!["conflict"],
        ),
    ];
    assert_eq!(table.len(), 13);
    for (what, after, settings, plan, gh, missing, status, note, hooks) in table {
        let left = one_delivery(after, settings, &format!(r#""1": {{{plan}}}"#), gh, missing);
        assert_eq!(left.status, status, "{what}: {}", left.error);
        assert_eq!(left.attempts, 1, "{what}");
        assert!(left.error.starts_with(&note), "{what}: {}", left.error);
        assert_eq!(left.syncs, 1, "{what}");
        assert_eq!(left.hooks, hooks, "{what}");
    }
}

/// (i) A sync that did not finish is a failed attempt, retried until the
/// last attempt makes the row `dead`. A failed sync's error is the end of
/// its own output, decoded lossily, with control characters other than
/// newline and tab removed.
#[test]
fn a_sync_that_did_not_finish_is_retried() {
    for (what, plan, error) in [
        ("exit 1 without a report", r#""code": 1"#, "\n"),
        (
            "past its limit",
            r#""code": "hang""#,
            "bash sync-upstream.sh: killed after 2 s",
        ),
        ("ended by a signal", r#""code": "signal""#, "\n"),
        (
            "exit 1 with control characters in its output",
            r#""code": 1, "stdout": {"hex": "ff1b5b316d0a"}, "stderr": "e\u0007\n""#,
            "\u{fffd}[1m\n\ne\n",
        ),
    ] {
        let plans = format!(r#""1": {{{plan}}}, "2": {{{plan}}}"#);
        let left = one_delivery("upkeep", r#""assist_cmd": "notify""#, &plans, "", "");
        assert_eq!(
            (left.status.as_str(), left.attempts, left.error.as_str()),
            ("dead", 2, error),
            "{what}"
        );
        assert_eq!(left.syncs, 2, "{what}");
        assert_eq!(left.hooks, ["dead"], "{what}");
    }
}
