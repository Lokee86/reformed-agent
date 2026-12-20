//! The worker loop against `tests/fixtures/worker-loop.json`: for each case,
//! the queue rows the script left and every command it ran, rebuilt by
//! `gen_worker_loop.py` (checked by
//! `tests/test_upstream_webhook_worker_parity.py`). Where the script raised,
//! or where the port differs on purpose, the case's `port` gives the rows
//! the port must leave instead. Then the loop's safety properties, each with
//! its own test.

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use hermes_py::{dumps, loads, str_of, Py};
use rusqlite::Connection;

use crate::command::Tools;
use crate::queue::{Publisher, QueueError, SqliteQueue};
use crate::worker::{process, run_worker, until_written, SyncOptions, WorkerConfig};
use crate::worker_git_tests::{blob, case, event, int, repository, work, write_script, Work};

const NOW: &str = "2026-12-06T00:00:00+00:00";

static FIXTURE: LazyLock<Py> =
    LazyLock::new(|| loads(include_str!("../tests/fixtures/worker-loop.json")).unwrap());

/// The `worker` flags, as argparse names them: the fixture's `base`, then
/// the case's `settings`.
pub(crate) fn config(root: &Path, case: &Py) -> WorkerConfig {
    let mut settings = FIXTURE.get("base").unwrap().clone();
    if let Some(Py::Dict(own)) = case.get("settings") {
        for (key, value) in own {
            settings.set(key, value.clone());
        }
    }
    let text = |key: &str| str_of(settings.get(key).unwrap());
    let on = |key: &str| settings.get(key) == Some(&Py::Bool(true));
    let number = |key: &str| int(settings.get(key).unwrap());
    let labels = |key: &str| {
        text(key)
            .split(',')
            .map(|label| hermes_py::strip(label).to_string())
            .filter(|label| !label.is_empty())
            .collect()
    };
    let assist = hermes_py::strip(&text("assist_cmd")).to_string();
    WorkerConfig {
        repo_root: root.to_path_buf(),
        poll_interval: Duration::from_secs(u64::try_from(number("poll_interval_sec")).unwrap()),
        max_attempts: number("max_attempts"),
        sync: SyncOptions {
            strategy: text("strategy"),
            allow_risk_paths: on("allow_risk_paths"),
            conflict_label: text("conflict_label"),
            no_tests: on("no_tests"),
            no_pr: on("no_pr"),
            draft_pr: on("draft_pr"),
            pr_labels: text("pr_labels"),
            run_redteam_gate: !on("no_redteam_gate"),
            redteam_cmd: text("redteam_cmd"),
            run_elite_gate: on("elite_gate"),
            elite_cmd: text("elite_cmd"),
            elite_rollback_cmd: text("elite_rollback_cmd"),
            timeout: Duration::from_secs(
                u64::try_from(number("sync_timeout_sec").max(60)).unwrap(),
            ),
        },
        assist_cmd: Some(assist).filter(|hook| !hook.is_empty()),
        hook_timeout: crate::worker::HOOK_TIMEOUT,
        parity_drift_enabled: !on("disable_parity_drift_check"),
        parity_upstream_ref: text("parity_upstream_ref"),
        parity_parent_issue: number("parity_parent_issue"),
        parity_labels: labels("parity_labels"),
        open_parity_issue: !on("no_parity_open_issues"),
        global_parity_enabled: !on("disable_global_parity_check"),
        global_parity_parent_issue: number("global_parity_parent_issue"),
        global_parity_labels: labels("global_parity_labels"),
        open_global_parity_issue: !on("no_global_parity_open_issues"),
        global_parity_max_queue_commits: number("global_parity_max_queue_commits"),
        upkeep_enabled: !on("disable_upkeep_commit_queue"),
        upkeep_labels: labels("upkeep_commit_labels"),
        upkeep_parent_issue: number("upkeep_commit_parent_issue"),
        upkeep_state_path: text("upkeep_commit_state_path"),
        upkeep_max_per_event: number("upkeep_commit_max_per_event"),
        allow_python_test_surfaces: on("allow_python_test_surfaces"),
        now: || NOW.to_string(),
    }
}

/// Writes the fake `bash` and the case's sync plans; queues its events.
pub(crate) fn prepare(work: &Work, case: &Py) -> SqliteQueue {
    let bin = work.bin();
    write_script(&bin.join("bash"), &str_of(FIXTURE.get("bash").unwrap()));
    if let Some(Py::Dict(plans)) = case.get("bash") {
        for (n, plan) in plans {
            for (key, name) in [("stdout", "out"), ("stderr", "err"), ("report", "report")] {
                if let Some(content) = plan.get(key) {
                    fs::write(bin.join(format!("bash-{n}-{name}")), blob(content)).unwrap();
                }
            }
            if plan.get("named") == Some(&Py::Bool(true)) {
                fs::write(bin.join(format!("bash-{n}-named")), "").unwrap();
            }
            let code = plan.get("code").map_or("0".to_string(), str_of);
            fs::write(bin.join(format!("bash-{n}-code")), format!("{code}\n")).unwrap();
        }
    }
    let queue = SqliteQueue::open(&work.dir.path().join("queue.db")).unwrap();
    let Some(Py::List(events)) = case.get("events") else {
        panic!("no events")
    };
    for spec in events {
        let event = event(spec);
        assert!(queue.enqueue(&event, &event.delivery_id).unwrap());
    }
    queue
}

/// The rows as the generator reads them.
fn rows(work: &Work) -> Py {
    let conn = Connection::open(work.dir.path().join("queue.db")).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT id, delivery_id, status, attempts, last_error FROM queue_events ORDER BY id",
        )
        .unwrap();
    let found = statement
        .query_map([], |r| {
            Ok(Py::List(vec![
                Py::Int(r.get::<_, i64>(0)?.into()),
                Py::Str(r.get(1)?),
                Py::Str(r.get(2)?),
                Py::Int(r.get::<_, i64>(3)?.into()),
                r.get::<_, Option<String>>(4)?.map_or(Py::Null, Py::Str),
            ]))
        })
        .unwrap();
    Py::List(found.map(Result::unwrap).collect())
}

/// `value` as JSON text, with the case's repository named `<repo>`.
fn aliased(value: &Py, root: &Path) -> String {
    let mut out = dumps(value, None, true);
    for path in [fs::canonicalize(root).unwrap(), root.to_path_buf()] {
        let quoted = dumps(&Py::from(path.display().to_string()), None, false);
        out = out.replace(&quoted[1..quoted.len() - 1], "<repo>");
    }
    out
}

/// Runs `case` to an empty queue; returns its work folder and repository.
fn run_case(case: &Py) -> (Work, tempfile::TempDir) {
    let root = repository();
    let work = work(root.path(), case);
    let queue = prepare(&work, case);
    run_worker(&work.tools, &config(root.path(), case), &queue, true).unwrap();
    (work, root)
}

#[test]
fn the_loop_does_what_the_script_did() {
    let Some(Py::List(cases)) = FIXTURE.get("cases") else {
        panic!("no cases")
    };
    assert_eq!(cases.len(), 11);
    for (n, case) in cases.iter().enumerate() {
        let (work, root) = run_case(case);
        let expected = case.get("expected").unwrap();
        let got_rows = aliased(&rows(&work), root.path());
        if let Some(port) = case.get("port") {
            assert_eq!(
                got_rows,
                dumps(port, None, true),
                "case {n}: the port's rows"
            );
            continue;
        }
        assert!(expected.get("raises").is_none(), "case {n}: no port rows");
        assert_eq!(
            got_rows,
            dumps(expected.get("rows").unwrap(), None, true),
            "case {n}"
        );
        let log = Py::List(work.log().into_iter().map(Py::strs).collect());
        let want = dumps(expected.get("log").unwrap(), None, true);
        assert_eq!(aliased(&log, root.path()), want, "case {n}: log");
    }
}

/// A case with one event and the given settings and sync plans.
fn loop_case(id: &str, settings: &str, plans: &str, gh: &str) -> Py {
    case(&format!(
        r#"{{"events": [{{"delivery_id": "{id}", "after": "upkeep"}}], "settings": {{{settings}}},
            "bash": {{{plans}}}{gh}}}"#
    ))
}

/// (a) A sync run past its timeout is killed and is a failed attempt: the
/// row is retried and then `dead`, never left `processing`, and the hook
/// is told.
#[test]
fn a_sync_past_its_timeout_is_a_failed_attempt_and_the_row_ends_dead() {
    let hang = r#""1": {"code": "hang"}, "2": {"code": "hang"}"#;
    let case = loop_case("d-1", r#""assist_cmd": "notify""#, hang, "");
    let root = repository();
    let work = work(root.path(), &case);
    let queue = prepare(&work, &case);
    let mut config = config(root.path(), &case);
    config.sync.timeout = Duration::from_millis(300);
    let started = Instant::now();
    run_worker(&work.tools, &config, &queue, true).unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    let rows = aliased(&rows(&work), root.path());
    let error = "bash sync-upstream.sh: killed after 0.3 s";
    assert_eq!(rows, format!(r#"[[1, "d-1", "dead", 2, "{error}"]]"#));
    let hooks: Vec<_> = work.log().into_iter().filter(|e| e[0] == "hook").collect();
    assert_eq!(hooks.len(), 1);
    assert_eq!(
        hooks[0][2..7],
        [
            "d-1",
            "NousResearch/hermes-agent",
            "refs/heads/main",
            "upkeep",
            "dead"
        ]
    );
}

/// (b) A retried row opens no second issue for a commit, and (d) no issue
/// or comment names the repository's or the reports' folder.
#[test]
fn a_retry_opens_no_issue_twice_and_public_text_names_no_folder() {
    let plans =
        r#""1": {"report": "status: failed\n", "named": true, "code": 1}, "2": {"code": 1}"#;
    let settings = r#""disable_upkeep_commit_queue": false, "upkeep_commit_max_per_event": 3"#;
    let gh = r#", "gh": {"stdout": "https://x/issues/9\n", "code": 0}"#;
    let (work, root) = run_case(&loop_case("d-1", settings, plans, gh));
    let rows = dumps(&rows(&work), None, false);
    assert!(rows.contains(r#""dead", 2"#), "{rows}");
    let log = work.log();
    let gh: Vec<_> = log.iter().filter(|e| e[0] == "gh").collect();
    let titles: Vec<_> = gh
        .iter()
        .filter(|e| e[2..4] == ["issue", "create"])
        .map(|e| e[5].clone())
        .collect();
    assert_eq!(titles.len(), 3, "one issue per commit: {titles:?}");
    let mut once = titles.clone();
    once.dedup();
    assert_eq!(once, titles, "an issue was opened twice");
    let folders = [
        fs::canonicalize(root.path()).unwrap().display().to_string(),
        root.path().display().to_string(),
        work.dir.path().display().to_string(),
    ];
    for entry in gh {
        for folder in &folders {
            assert!(!entry[3..].iter().any(|a| a.contains(folder)), "{entry:?}");
        }
    }
}

/// (c) A row whose delivery id is not a safe file name is `dead` before
/// any command runs or anything is written for it.
#[test]
fn an_unsafe_delivery_id_is_dead_before_any_command() {
    for id in ["../x", "a/b", "state", "seen", ""] {
        let case = loop_case(
            id,
            r#""assist_cmd": "notify", "disable_upkeep_commit_queue": false"#,
            "",
            "",
        );
        let (work, _root) = run_case(&case);
        assert!(work.log().is_empty(), "{id}: {:?}", work.log());
        let rows = dumps(&rows(&work), None, false);
        assert!(rows.contains(r#""dead", 1, "delivery id"#), "{id}: {rows}");
    }
}

/// (e) A sync that cannot start is a failed attempt: retried, then `dead`,
/// with the hook told even when the hook itself cannot start.
#[test]
fn a_failure_before_or_after_the_sync_is_a_failed_attempt() {
    let case = loop_case("d-1", r#""assist_cmd": "notify""#, "", "");
    let root = repository();
    let mut work = work(root.path(), &case);
    let queue = prepare(&work, &case);
    work.tools.bash = work.bin().join("no-such-bash");
    run_worker(&work.tools, &config(root.path(), &case), &queue, true).unwrap();
    let got = aliased(&rows(&work), root.path());
    assert!(got.starts_with(r#"[[1, "d-1", "dead", 2, ""#), "{got}");
    assert!(got.contains("bash sync-upstream.sh: not started"), "{got}");
}

/// (f) A report folder that cannot be made stops the loop before any row
/// is claimed.
#[test]
fn a_report_folder_that_cannot_be_made_claims_nothing() {
    let case = loop_case("d-1", "", "", "");
    let root = repository();
    let work = work(root.path(), &case);
    let queue = prepare(&work, &case);
    let file = work.dir.path().join("a-file");
    fs::write(&file, "").unwrap();
    let error = run_worker(&work.tools, &config(&file, &case), &queue, true).unwrap_err();
    assert!(error.starts_with("could not create"), "{error}");
    assert_eq!(
        dumps(&rows(&work), None, false),
        r#"[[1, "d-1", "pending", 0, null]]"#
    );
}

/// (g) Without `stop_when_empty` the loop waits out an empty poll and then
/// takes a row queued later.
#[test]
fn the_loop_waits_for_a_row_queued_later() {
    let case = loop_case(
        "d-1",
        "",
        r#""1": {"report": "status: ok\n", "named": true}"#,
        "",
    );
    let root = repository();
    let work = work(root.path(), &case);
    drop(prepare(&work, &case));
    let db = work.dir.path().join("queue.db");
    Connection::open(&db)
        .unwrap()
        .execute("UPDATE queue_events SET status='later'", [])
        .unwrap();
    let mut config = config(root.path(), &case);
    config.poll_interval = Duration::from_millis(20);
    let tools = Tools {
        git: work.tools.git.clone(),
        gh: work.tools.gh.clone(),
        timeout: work.tools.timeout,
        cargo: work.tools.cargo.clone(),
        cargo_timeout: work.tools.cargo_timeout,
        bash: work.tools.bash.clone(),
        stop: Default::default(),
    };
    let queue = SqliteQueue::open(&db).unwrap();
    let worker = std::thread::spawn(move || run_worker(&tools, &config, &queue, false));
    std::thread::sleep(Duration::from_millis(200));
    let conn = Connection::open(&db).unwrap();
    conn.execute("UPDATE queue_events SET status='pending'", [])
        .unwrap();
    let started = Instant::now();
    let status = || -> String {
        conn.query_row("SELECT status FROM queue_events", [], |r| r.get(0))
            .unwrap()
    };
    while status() != "done" {
        assert!(started.elapsed() < Duration::from_secs(20), "{}", status());
        std::thread::sleep(Duration::from_millis(20));
    }
    // The loop has no stop but an error: a dropped table ends it.
    conn.execute("DROP TABLE queue_events", []).unwrap();
    assert!(worker.join().unwrap().is_err());
}

/// (h) A claim that finds the queue locked past its busy budget is not an
/// error: the loop polls again and takes the row once the lock is gone.
#[test]
fn a_claim_locked_past_its_busy_budget_polls_again() {
    let case = loop_case(
        "d-1",
        "",
        r#""1": {"report": "status: ok\n", "named": true}"#,
        "",
    );
    let root = repository();
    let work = work(root.path(), &case);
    let queue = prepare(&work, &case);
    let mut config = config(root.path(), &case);
    config.poll_interval = Duration::from_millis(20);
    let tools = Tools {
        git: work.tools.git.clone(),
        gh: work.tools.gh.clone(),
        timeout: work.tools.timeout,
        cargo: work.tools.cargo.clone(),
        cargo_timeout: work.tools.cargo_timeout,
        bash: work.tools.bash.clone(),
        stop: Default::default(),
    };
    let lock = Connection::open(work.dir.path().join("queue.db")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let worker = std::thread::spawn(move || run_worker(&tools, &config, &queue, true));
    std::thread::sleep(Duration::from_secs(6));
    lock.execute_batch("COMMIT").unwrap();
    worker.join().unwrap().unwrap();
    assert!(
        dumps(&rows(&work), None, false).starts_with(r#"[[1, "d-1", "done", 1"#),
        "{}",
        dumps(&rows(&work), None, false)
    );
}

/// (i) With `stop_when_empty`, an empty queue ends the loop at once.
#[test]
fn an_empty_queue_ends_a_loop_that_stops_when_empty() {
    let case = loop_case("d-1", "", "", "");
    let root = repository();
    let work = work(root.path(), &case);
    let queue = prepare(&work, &case);
    Connection::open(work.dir.path().join("queue.db"))
        .unwrap()
        .execute("DELETE FROM queue_events", [])
        .unwrap();
    let config = config(root.path(), &case);
    let tools = Tools {
        git: work.tools.git.clone(),
        gh: work.tools.gh.clone(),
        timeout: work.tools.timeout,
        cargo: work.tools.cargo.clone(),
        cargo_timeout: work.tools.cargo_timeout,
        bash: work.tools.bash.clone(),
        stop: Default::default(),
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(run_worker(&tools, &config, &queue, true)));
    receiver
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
}

/// (j) An outcome write that finds the queue locked past its busy budget is
/// written again once the lock is gone, so the worker goes on; once the
/// worker is stopped it is not, and the row stays `processing` for recovery.
#[test]
fn an_outcome_locked_past_its_busy_budget_is_written_again() {
    let case = loop_case("a/b", "", "", "");
    let root = repository();
    let work = work(root.path(), &case);
    let queue = prepare(&work, &case);
    let item = queue.claim_next().unwrap().unwrap();
    let config = config(root.path(), &case);
    let lock = Connection::open(work.dir.path().join("queue.db")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| process(&work.tools, &config, &queue, &item));
        std::thread::sleep(Duration::from_secs(6));
        lock.execute_batch("COMMIT").unwrap();
        worker.join().unwrap().unwrap();
    });
    let rows = dumps(&rows(&work), None, false);
    assert!(rows.contains(r#""dead", 1, "delivery id"#), "{rows}");
    work.tools.stop.store(true, Ordering::SeqCst);
    let mut tries = [Err(QueueError::Busy("locked".into())), Ok(false)].into_iter();
    let error = until_written(&work.tools, || tries.next().unwrap()).unwrap_err();
    assert_eq!(error, "locked");
}

/// (k) A sync's record that finds the queue locked past its busy budget is
/// written again once the lock is gone, so recovery can still tell whether
/// the sync runs.
#[test]
fn a_sync_record_locked_past_its_busy_budget_is_written_again() {
    let case = loop_case("d-1", "", r#""1": {"code": "hang"}"#, "");
    let root = repository();
    let work = work(root.path(), &case);
    let queue = prepare(&work, &case);
    // `run_worker` makes it; the stop reads it.
    fs::create_dir_all(root.path().join(".sync-reports")).unwrap();
    let item = queue.claim_next().unwrap().unwrap();
    let config = config(root.path(), &case);
    let lock = Connection::open(work.dir.path().join("queue.db")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let recorded = std::thread::scope(|scope| {
        let worker = scope.spawn(|| process(&work.tools, &config, &queue, &item));
        std::thread::sleep(Duration::from_secs(6));
        lock.execute_batch("COMMIT").unwrap();
        let recorded = (0..1000).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            queue.processing().unwrap()[0].sync.is_some()
        });
        // The hanging sync ends at the stop, before any assertion.
        work.tools.stop.store(true, Ordering::SeqCst);
        worker.join().unwrap().unwrap();
        recorded
    });
    assert!(recorded, "the sync was never recorded");
}

/// (l) Persistent `SQLITE_BUSY` without a stop signal terminates after
/// `MAX_BUSY_WRITE_ATTEMPTS`, while non-busy errors fail immediately.
#[test]
fn persistent_busy_write_stops_at_retry_budget_and_non_busy_fails_immediately() {
    let case = loop_case("d-2", "", "", "");
    let root = repository();
    let work = work(root.path(), &case);
    let mut busy_calls = 0usize;
    let err = until_written(&work.tools, || {
        busy_calls += 1;
        Err(QueueError::Busy("still locked".into()))
    })
    .unwrap_err();
    assert_eq!(err, "still locked");
    assert_eq!(busy_calls, crate::worker::MAX_BUSY_WRITE_ATTEMPTS);

    let mut other_calls = 0usize;
    let err = until_written(&work.tools, || {
        other_calls += 1;
        Err(QueueError::Failed("disk full".into()))
    })
    .unwrap_err();
    assert_eq!(err, "disk full");
    assert_eq!(other_calls, 1);
}
