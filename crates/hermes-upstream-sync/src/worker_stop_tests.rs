//! Stopping the loop: once `Tools::stop` is set, the running child's group
//! is killed, a row whose sync did not finish goes back to `pending` with
//! its attempt not counted, a row whose sync finished keeps its own status
//! and is never run again, and the loop returns without claiming another
//! row. Uses the fake `bash` of `tests/fixtures/worker-loop.json`; the
//! signals themselves are tested against the binary in
//! `tests/worker_signal.rs`.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::worker::{effect, run_worker, WorkerConfig};
use crate::worker_git_tests::{case, repository, work, Work};
use crate::worker_loop_tests::{config, prepare};

/// Runs the loop on its own thread until `started` holds, sets the stop,
/// and gives what the loop returned; fails if it does not return within
/// 10 s of the stop.
fn stop_when(
    work: &Work,
    config: WorkerConfig,
    started: impl Fn(&Work) -> bool,
) -> Result<(), String> {
    let queue = crate::queue::SqliteQueue::open(&work.dir.path().join("queue.db")).unwrap();
    let tools = crate::command::Tools {
        git: work.tools.git.clone(),
        gh: work.tools.gh.clone(),
        timeout: work.tools.timeout,
        cargo: work.tools.cargo.clone(),
        cargo_timeout: work.tools.cargo_timeout,
        bash: work.tools.bash.clone(),
        stop: work.tools.stop.clone(),
    };
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || sender.send(run_worker(&tools, &config, &queue, false)));
    let began = Instant::now();
    while !started(work) {
        assert!(began.elapsed() < Duration::from_secs(20), "never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    work.tools.stop.store(true, Ordering::SeqCst);
    receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the loop did not stop")
}

fn row(work: &Work) -> (String, i64, String) {
    Connection::open(work.dir.path().join("queue.db"))
        .unwrap()
        .query_row(
            "SELECT status, attempts, last_error FROM queue_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

/// What ran: (sync runs, hook runs).
fn runs(work: &Work) -> (usize, usize) {
    let log = work.log();
    let bash = |hook: bool| {
        log.iter()
            .filter(|e| e[0] == "bash" && (e[2] == "-lc") == hook)
            .count()
    };
    (bash(false), bash(true))
}

/// (s1) A sync cut short by the stop is not a failed attempt: with one
/// attempt allowed the row would otherwise be `dead`; it is `pending` with
/// its attempts as before the claim, no hook runs, and the next worker
/// runs it.
#[test]
fn a_stopped_sync_goes_back_to_pending_uncounted() {
    let case = case(
        r#"{"events": [{"delivery_id": "d-1"}], "settings": {"max_attempts": 1, "assist_cmd": "notify"},
            "bash": {"1": {"code": "hang"}, "2": {"report": "status: ok\n", "named": true}}}"#,
    );
    let root = repository();
    let work = work(root.path(), &case);
    prepare(&work, &case);
    let began = Instant::now();
    stop_when(&work, config(root.path(), &case), |work| runs(work).0 == 1).unwrap();
    assert!(began.elapsed() < Duration::from_secs(25));
    let (status, attempts, error) = row(&work);
    assert_eq!((status.as_str(), attempts), ("pending", 0), "{error}");
    assert_eq!(
        error,
        "not counted: the worker stopped during the attempt: bash sync-upstream.sh: killed as the worker stopped"
    );
    assert_eq!(runs(&work), (1, 0));
    work.tools.stop.store(false, Ordering::SeqCst);
    let queue = crate::queue::SqliteQueue::open(&work.dir.path().join("queue.db")).unwrap();
    run_worker(&work.tools, &config(root.path(), &case), &queue, true).unwrap();
    assert_eq!(row(&work).0, "done");
    assert_eq!(runs(&work), (2, 0));
}

/// (s2) A sync that finished before the stop keeps its own status, and is
/// never run again, whether the stop comes whilst its output is still held
/// open, during a check after it, or during the hook.
#[test]
fn a_sync_that_finished_before_the_stop_keeps_its_status() {
    let ok = r#""report": "status: ok\n", "named": true"#;
    let conflict = r#""report": "status: conflict\n", "named": true, "code": 1"#;
    let table = [
        // Output held open: the sync exited 0 and a child of it keeps the
        // pipe.
        (
            "{}",
            format!(r#"{ok}, "code": "hold""#),
            false,
            "done",
            "ok; cli_drift=none; global_drift=none; upkeep_created=0",
        ),
        // A check after the sync: `cargo` hangs.
        (
            r#"{"disable_global_parity_check": false}"#,
            ok.to_string(),
            true,
            "done",
            "ok; check_error=cargo run: killed as the worker stopped",
        ),
        // The hook after a conflict hangs.
        (
            r#"{"assist_cmd": "hang"}"#,
            conflict.to_string(),
            false,
            "conflict",
            "conflict; upkeep_created=0",
        ),
    ];
    for (settings, plan, slow_cargo, status, note) in table {
        let case = case(&format!(
            r#"{{"events": [{{"delivery_id": "d-1"}}], "settings": {settings}, "bash": {{"1": {{{plan}}}}}}}"#
        ));
        let root = repository();
        let mut work = work(root.path(), &case);
        prepare(&work, &case);
        let slow = work.dir.path().join("slow");
        if slow_cargo {
            fs::create_dir(&slow).unwrap();
            let cargo = slow.join("cargo");
            fs::write(
                &cargo,
                "#!/bin/sh\ntouch \"${0%/*}/started\"\nexec sleep 30\n",
            )
            .unwrap();
            fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
            work.tools.cargo = cargo;
        }
        // The held sync has exited once its report is half a second old.
        let report = root.path().join(".sync-reports/upstream-sync-1.txt");
        let started = |work: &Work| match (slow_cargo, settings.contains("hang")) {
            (true, _) => slow.join("started").exists(),
            (_, true) => runs(work).1 == 1,
            _ => fs::metadata(&report)
                .and_then(|m| m.modified())
                .is_ok_and(|at| {
                    at.elapsed()
                        .is_ok_and(|age| age > Duration::from_millis(500))
                }),
        };
        let mut config = config(root.path(), &case);
        config.sync.timeout = Duration::from_secs(60);
        stop_when(&work, config, started).unwrap();
        let (got, attempts, error) = row(&work);
        assert_eq!((got.as_str(), attempts), (status, 1), "{settings}: {error}");
        assert!(error.starts_with(note), "{settings}: {error}");
        assert_eq!(runs(&work).0, 1, "{settings}");
    }
}

/// Recovery assumes an effect it cannot rule out: when the claim time or
/// the report folder cannot be read (a file, or no folder at all), or a
/// report is as new as the claim. Another run's older report is no effect.
#[test]
fn an_effect_that_cannot_be_ruled_out_is_assumed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("reports");
    fs::write(&file, "").unwrap();
    let now = hermes_py::utc_isoformat();
    let seen = |dir: &std::path::Path, claimed: &str| effect(dir, claimed).unwrap_or_default();
    assert!(seen(&file, &now).starts_with("its reports cannot be read"));
    assert!(seen(dir.path(), "now").starts_with("its claim time \"now\""));
    assert!(seen(&dir.path().join("none"), &now).starts_with("its reports cannot be read"));
    fs::write(dir.path().join("other.txt"), "").unwrap();
    assert_eq!(effect(dir.path(), &now), None);
    fs::write(dir.path().join("upstream-sync-1.txt"), "").unwrap();
    assert!(seen(dir.path(), &now).contains("wrote the report upstream-sync-1.txt"));
    assert_eq!(effect(dir.path(), "2999-01-01T00:00:00+00:00"), None);
}

/// (s3) A loop waiting between empty polls returns soon after the stop,
/// not at the end of its poll interval.
#[test]
fn a_waiting_loop_returns_at_the_stop() {
    let case = case(r#"{"events": [], "settings": {"poll_interval_sec": 30}}"#);
    let root = repository();
    let work = work(root.path(), &case);
    prepare(&work, &case);
    let began = Instant::now();
    stop_when(&work, config(root.path(), &case), |_| {
        began.elapsed() > Duration::from_millis(200)
    })
    .unwrap();
    assert!(began.elapsed() < Duration::from_secs(5));
}
