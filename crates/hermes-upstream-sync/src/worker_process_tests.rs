//! More safety properties of running commands, each with its own test (the
//! rest are in `worker_git_tests`, whose fixtures and fakes these reuse).

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use hermes_py::str_of;

use crate::command::{run, WorkerError};
use crate::git;
use crate::worker_git_tests::{case, drift, repository, work};

static NO_STOP: AtomicBool = AtomicBool::new(false);

/// (e) A commit argument that begins with a dash is never read as an option
/// by `git show`, which would write the file `--output=` names.
#[test]
fn commit_paths_does_not_take_an_option_for_a_commit() {
    let root = repository();
    let work = work(root.path(), &case("{}"));
    for sha in ["--output=pwned", "--output=../pwned", "-n1"] {
        let paths = git::commit_paths(&work.tools, root.path(), sha).unwrap();
        assert!(paths.is_empty(), "{sha}: {paths:?}");
    }
    assert!(work.log().is_empty());
    assert!(!root.path().join("pwned").exists());
    assert!(!root.path().join("../pwned").exists());
}

/// (f) The comment and the issue name the report file, never the folder
/// it is in; the returned path stays whole.
#[test]
fn the_public_text_names_the_report_file_not_its_folder() {
    let root = repository();
    let work = work(
        root.path(),
        &case(r#"{"gh": {"stdout": "https://example.invalid/issues/9\n", "code": 0}}"#),
    );
    let spec = case(
        r#"{"upstream_ref": "refs/remotes/upstream/main", "parent_issue": 7,
            "open_parity_issue": true, "parity_labels": [], "enabled": true}"#,
    );
    let result = drift(&work.tools, root.path(), &work.reports(), &spec).unwrap();
    let folder = work.reports().display().to_string();
    assert_eq!(
        result.get("artifact_path").map(str_of),
        Some(format!("{folder}/cli-surface-drift-d-1.json"))
    );
    let log = work.log();
    let bodies: Vec<&String> = log
        .iter()
        .filter(|entry| entry[0] == "gh")
        .map(|entry| &entry[entry.iter().position(|a| a == "--body").unwrap() + 1])
        .collect();
    assert_eq!(bodies.len(), 2);
    for body in bodies {
        assert!(
            body.contains("- artifact: `cli-surface-drift-d-1.json`"),
            "{body}"
        );
        assert!(!body.contains(&folder), "{body}");
        assert!(
            !body.contains(&work.dir.path().display().to_string()),
            "{body}"
        );
    }
}

/// Whether process `pid` is gone (a zombie awaiting its parent is gone).
fn gone(pid: &str) -> bool {
    for _ in 0..50 {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        let stat = String::from_utf8(out.stdout).unwrap();
        if stat.trim().is_empty() || stat.trim().starts_with('Z') {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// (g) The timeout bounds the whole run: a child that exits but leaves a
/// descendant holding its pipes, and one that is still running with such a
/// descendant, each end in `TimedOut` on time with the descendant killed.
#[test]
fn a_descendant_holding_a_pipe_cannot_outlast_the_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("spawner");
    fs::write(
        &script,
        "#!/bin/sh\nsleep 30 &\necho $! > \"$1\"\n[ \"$2\" = wait ] && wait\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    for mode in ["exit", "wait"] {
        let pid_file = dir.path().join(format!("pid-{mode}"));
        let args = [pid_file.to_str().unwrap(), mode];
        let started = Instant::now();
        let error = run(
            &script,
            &args,
            dir.path(),
            Duration::from_millis(500),
            &NO_STOP,
        )
        .unwrap_err();
        assert!(
            matches!(error, WorkerError::TimedOut { .. }),
            "{mode}: {error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{mode}");
        let pid = fs::read_to_string(&pid_file).unwrap();
        assert!(gone(pid.trim()), "{mode}: {pid} still running");
    }
}

/// (h) A wait that fails is an error at once, not a run out to the
/// timeout. With `SIGCHLD` ignored (the disposition survives `exec`) Linux
/// reaps each child and `try_wait` fails; macOS keeps the child, so only
/// Linux has the fault. The test runs itself so.
#[cfg(target_os = "linux")]
#[test]
fn a_wait_that_fails_is_an_error_at_once() {
    const INNER: &str = "HERMES_TEST_SIGCHLD_IGNORED";
    if std::env::var_os(INNER).is_none() {
        let out = Command::new("bash")
            .args(["-c", "trap '' CHLD; exec \"$0\" \"$@\""])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worker_process_tests::a_wait_that_fails_is_an_error_at_once",
            ])
            .args(["--test-threads=1", "--nocapture"])
            .env(INNER, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let error = run(
        std::path::Path::new("sh"),
        &["-c", "echo hi"],
        dir.path(),
        Duration::from_secs(20),
        &NO_STOP,
    )
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10), "{error}");
    assert!(error.to_string().contains("not waited for"), "{error}");
}

/// (i) Output that cannot be used ends the run with the whole group killed:
/// a descendant that holds only `stderr` is gone when the error returns.
#[test]
fn a_read_error_on_one_stream_kills_the_group_holding_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("spawner");
    fs::write(
        &script,
        "#!/bin/sh\nsleep 30 >/dev/null &\necho $! > \"$1\"\nprintf '\\377'\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let pid_file = dir.path().join("pid");
    let args = [pid_file.to_str().unwrap()];
    let started = Instant::now();
    let error = run(
        &script,
        &args,
        dir.path(),
        Duration::from_secs(20),
        &NO_STOP,
    )
    .unwrap_err();
    assert!(matches!(error, WorkerError::NotUtf8 { .. }), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    let pid = fs::read_to_string(&pid_file).unwrap();
    assert!(gone(pid.trim()), "{pid} still running");
}

/// (j) A ref that begins with a dash is never read as an option by `git
/// show`, `ls-tree` or `rev-parse`: each helper answers as for a ref `git`
/// cannot find, without running `git`.
#[test]
fn no_git_helper_takes_an_option_for_a_ref() {
    let root = repository();
    let work = work(root.path(), &case("{}"));
    let (tools, path) = (&work.tools, root.path());
    for git_ref in ["--output=pwned", "--output=../pwned", "-n1", "--all"] {
        assert!(!git::git_ref_exists(tools, path, git_ref).unwrap());
        let shown = git::git_show_file(tools, path, git_ref, "a.rs").unwrap();
        assert!(shown.is_none(), "{git_ref}");
        let surface = git::git_show_text_surface(tools, path, git_ref, &["a.rs", "d"]).unwrap();
        assert!(surface.is_none(), "{git_ref}");
        assert!(git::collect_cli_surface(tools, path, git_ref)
            .unwrap()
            .is_none());
        assert!(git::commit_fields(tools, path, git_ref).unwrap().is_none());
    }
    assert!(work.log().is_empty());
    assert!(!root.path().join("pwned").exists());
    assert!(!root.path().join("../pwned").exists());
}
