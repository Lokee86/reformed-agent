//! The referenced-script walk's limits: the work budget, and reads refused or stalled before
//! any text is scanned. Every file is synthetic and lives in a temporary directory.

use std::fs;
use std::path::Path;

use super::scan_gateway_lifecycle;
use super::walk::{
    is_device_path, read_script, read_within, Budget, Limits, ScriptRead,
    MAX_REFERENCED_SCRIPT_BYTES, REASON_SPECIAL,
};
#[cfg(unix)]
use super::walk::{DEFAULT_LIMITS, REASON_SQLITE};
use super::walk_tests::{no_home, oversized, posix, refused, scan, scan_in, script, PYTHON};

fn scan_limited(command: &str, cwd: &Path, limits: Limits) -> bool {
    scan_gateway_lifecycle(command, Some(cwd), no_home(), limits).0
}

// --- budget -------------------------------------------------------------------------------------

fn limits(bytes: usize, lines: usize, line_bytes: usize, paths: usize) -> Limits {
    Limits {
        bytes,
        lines,
        line_bytes,
        paths,
    }
}

#[test]
fn root_text_limits_allow_the_exact_size_and_refuse_one_more() {
    let cwd = Path::new(".");
    assert!(!scan_limited(&"x".repeat(8), cwd, limits(8, 10, 8, 10)));
    assert!(scan_limited(&"x".repeat(9), cwd, limits(8, 10, 8, 10)));
    assert!(!scan_limited("one\ntwo", cwd, limits(100, 2, 100, 10)));
    assert!(scan_limited(
        "one\ntwo\nthree",
        cwd,
        limits(100, 2, 100, 10)
    ));
    assert!(scan_limited(
        "xxxxxxxxx\necho ok",
        cwd,
        limits(100, 10, 8, 10)
    ));
    // UTF-8 bytes count against the byte budget; characters against the line limit.
    assert!(!scan_limited("éé", cwd, limits(4, 10, 4, 10)));
    assert!(scan_limited("ééé", cwd, limits(4, 10, 4, 10)));
}

#[test]
fn unique_paths_spend_the_path_budget_once() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..3 {
        fs::write(dir.path().join(format!("s{i}.sh")), "echo ok\n").unwrap();
    }
    let paths = limits(MAX_REFERENCED_SCRIPT_BYTES, 1000, 1000, 2);
    assert!(!scan_limited("bash s0.sh && bash s1.sh", dir.path(), paths));
    let (blocked, refusal) = scan_gateway_lifecycle(
        "bash s0.sh && bash s1.sh && bash s2.sh",
        Some(dir.path()),
        no_home(),
        paths,
    );
    assert!(blocked && refusal.is_some_and(|r| r.contains("paths at depth 0")));
    let one = limits(MAX_REFERENCED_SCRIPT_BYTES, 1000, 1000, 1);
    assert!(!scan_limited(
        "bash s0.sh && bash s0.sh && sh s0.sh",
        dir.path(),
        one
    ));
    // A mention past the path budget ends the walk without a verdict.
    script(
        dir.path().join("note.py"),
        "open('./s1.sh')\n",
        Some(PYTHON),
    );
    assert!(!scan_limited(
        "bash s0.sh; ./note.py",
        dir.path(),
        limits(MAX_REFERENCED_SCRIPT_BYTES, 1000, 1000, 2)
    ));
}

#[test]
fn the_text_budget_spans_the_whole_walk() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("a.sh"),
        format!("echo {}\n", "a".repeat(10)),
    )
    .unwrap();
    fs::write(
        dir.path().join("b.sh"),
        format!("echo {}\n", "b".repeat(10)),
    )
    .unwrap();
    let small = limits(48, 1000, 1000, 10);
    assert!(!scan_limited("bash a.sh", dir.path(), small));
    assert!(scan_limited("bash a.sh;bash b.sh", dir.path(), small));
    let lines = limits(MAX_REFERENCED_SCRIPT_BYTES, 4, 1000, 10);
    fs::write(dir.path().join("many.sh"), "echo ok\n".repeat(10)).unwrap();
    assert!(scan_limited("bash many.sh", dir.path(), lines));
}

#[test]
fn rescans_are_free_once_and_only_for_accepted_text() {
    let mut budget = Budget::new(limits(20, 10, 20, 10));
    assert!(!budget.charge_text("never charged", true));
    assert!(budget.charge_text("echo ok", false));
    assert!(budget.charge_text("echo ok", true));
    assert!(budget.charge_text("echo ok", true));
    assert!(!budget.charge_text("echo ok", true));
}

#[test]
fn the_default_budget_admits_a_wide_benign_wrapper_graph() {
    let dir = tempfile::tempdir().unwrap();
    let mut hub = String::new();
    for i in 0..200 {
        let child = dir.path().join(format!("c{i}.sh"));
        fs::write(&child, "echo step && ls -la /tmp\n".repeat(20)).unwrap();
        hub.push_str(&format!("bash '{}'\n", posix(&child)));
    }
    let hub_path = dir.path().join("hub.sh");
    fs::write(&hub_path, &hub).unwrap();
    assert_eq!(scan(&format!("bash '{}'", posix(&hub_path))), (false, None));

    let evil = dir.path().join("evil.sh");
    fs::write(&evil, "hermes gateway restart\n").unwrap();
    hub.push_str(&format!("bash '{}'\n", posix(&evil)));
    fs::write(&hub_path, &hub).unwrap();
    assert_eq!(scan(&format!("bash '{}'", posix(&hub_path))), (true, None));
}

#[cfg(unix)]
#[test]
fn sqlite_files_in_the_home_are_refused_without_being_read() {
    let (home, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (home, elsewhere) = (home.path(), elsewhere.path());
    let db = script(home.join("cron_jobs.db"), "echo hi\n", None);
    let wal = script(home.join("State.SQLITE3-wal"), "echo hi\n", None);
    let link = elsewhere.join("run.sh");
    std::os::unix::fs::symlink(&db, &link).unwrap();
    for command in [
        format!("bash {}", posix(&db)),
        format!("bash {}", posix(&wal)),
        format!("bash {}", posix(&link)),
    ] {
        let (blocked, refusal) = scan_gateway_lifecycle(&command, None, home, DEFAULT_LIMITS);
        assert!(
            blocked
                && refusal
                    .as_deref()
                    .is_some_and(|r| r.contains(REASON_SQLITE)),
            "{command}: {refusal:?}"
        );
    }
    // Outside the home, a database is read like any file; a missing one is nothing to scan.
    let data = script(elsewhere.join("data.db"), "echo hi\n", None);
    assert_eq!(
        scan_gateway_lifecycle(
            &format!("bash {}", posix(&data)),
            None,
            home,
            DEFAULT_LIMITS
        ),
        (false, None)
    );
    let missing = home.join("gone.db");
    assert_eq!(
        scan_gateway_lifecycle(&posix(&missing), None, home, DEFAULT_LIMITS),
        (false, None)
    );
    // A database a script only names is not run, so it is skipped rather than refused.
    let names = script(
        home.join("names.py"),
        &format!("open('{}')\n", posix(&db)),
        Some(PYTHON),
    );
    assert_eq!(
        scan_gateway_lifecycle(&posix(&names), None, home, DEFAULT_LIMITS),
        (false, None)
    );
    // Prose naming a database is not a run of it.
    let state = home.join("state.db");
    fs::write(&state, "SQLite format 3\0").unwrap();
    let prose = format!(
        "Back up the sessions database ({}) each night",
        posix(&state)
    );
    assert_eq!(
        scan_gateway_lifecycle(&prose, None, home, DEFAULT_LIMITS),
        (false, None)
    );
}

#[test]
fn device_paths_are_refused_without_being_read() {
    for pipe in ["//./pipe/reformed-test", r"\\.\pipe\x", r"\\?\pipe\x"] {
        assert!(
            matches!(read_script(Path::new(pipe), 1024, no_home()), ScriptRead::Unsafe(r) if r.contains(REASON_SPECIAL)),
            "{pipe}"
        );
    }
    let (blocked, refusal) = scan("bash //./pipe/reformed-test");
    assert!(blocked && refusal.is_some_and(|r| r.contains(REASON_SPECIAL)));
    // A verbatim drive path is an ordinary file path.
    assert!(matches!(
        read_script(Path::new(r"\\?\C:\missing\x.sh"), 1024, no_home()),
        ScriptRead::Nothing
    ));
}

#[test]
fn verbatim_drive_and_network_share_paths_are_not_devices() {
    for path in [
        r"\\?\UNC\server\share\run.sh",
        "//?/unc/server/share",
        r"\\?\C:\x",
    ] {
        assert!(!is_device_path(Path::new(path)), "{path}");
    }
    for path in [
        r"\\.\pipe\x",
        "//./pipe/x",
        r"\\?\pipe\x",
        r"\\?\GLOBALROOT\Device\x",
        r"\\?\UN",
    ] {
        assert!(is_device_path(Path::new(path)), "{path}");
    }
    // A job whose workdir is a canonical network share runs its scripts from there.
    #[cfg(unix)]
    assert_eq!(
        scan_in("bash run.sh", Path::new(r"\\?\UNC\server\share\job")),
        (false, None)
    );
}

#[test]
fn substitution_bodies_count_only_for_a_lifecycle_command() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    script(cwd.join("restart.sh"), "reformed gateway restart\n", None);
    oversized(cwd.join("big.jsonl"));
    for command in ["x=\"$(bash ./restart.sh)\"", "echo \"`./restart.sh`\""] {
        assert_eq!(scan_in(command, cwd), (true, None), "{command}");
    }
    for command in [
        "Check `./big.jsonl` for errors each morning",
        "echo \"$(cat ./big.jsonl)\" \"$(./big.jsonl)\"",
        "echo `pgrep reformed`",
    ] {
        assert_eq!(scan_in(command, cwd), (false, None), "{command}");
    }
}

#[test]
fn a_read_that_does_not_finish_in_time_fails_closed() {
    let (hold, gate) = std::sync::mpsc::channel::<()>();
    let slow = read_within(
        Path::new("slow.sh"),
        std::time::Duration::from_millis(20),
        move || {
            let _ = gate.recv();
            ScriptRead::Nothing
        },
    );
    assert!(matches!(
        slow,
        ScriptRead::Stalled(reason)
            if reason == "`slow.sh` could not be read within the 5 s scan time limit"
    ));
    drop(hold);
}

#[test]
fn prose_paths_fail_closed_only_when_executable() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for name in ["ledger.db", "app.log"] {
        fs::write(cwd.join(name), "x".repeat(MAX_REFERENCED_SCRIPT_BYTES + 1)).unwrap();
    }
    fs::write(cwd.join("notes.txt"), "reformed gateway restart\n").unwrap();
    for prompt in [
        "Summarise spend from the budget database (./ledger.db) weekly",
        "Summarise the errors (./app.log) each morning",
    ] {
        assert_eq!(scan_in(prompt, cwd), (false, None), "{prompt}");
    }
    // An executable file is still a run, and any file's lifecycle command still counts.
    oversized(cwd.join("big.sh"));
    assert!(refused(scan_in("./big.sh is large", cwd)));
    assert_eq!(scan_in("./notes.txt holds notes", cwd), (true, None));
}
