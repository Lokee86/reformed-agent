//! `run-repo-ci` against stand-in tools: the steps, their order and the exit codes.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const STUB: &str = "#!/bin/sh\n\
line=\"$(basename \"$0\") $*\"\n\
echo \"$line\" >> \"$STUB_LOG\"\n\
[ -n \"$STUB_FAIL\" ] && case \"$line\" in *\"$STUB_FAIL\"*) exit 9;; esac\n\
[ \"$line\" = \"cargo nextest --version\" ] && [ -n \"$STUB_NO_NEXTEST\" ] && exit 1\n\
[ \"$line\" = \"git -C $STUB_ROOT remote get-url upstream\" ] && [ -n \"$STUB_NO_REMOTE\" ] && exit 2\n\
exit 0\n";

fn run(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (Output, Vec<String>) {
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["cargo", "bash", "git", "python3"] {
        let path = bin.join(name);
        fs::write(&path, STUB).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let log = dir.join("log.txt");
    let _ = fs::remove_file(&log);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes-parity-tools"));
    command
        .arg("run-repo-ci")
        .args(args)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("STUB_LOG", &log)
        .env("STUB_ROOT", root.canonicalize().unwrap())
        .env("UPSTREAM_REVISION", "abc123");
    // `run-repo-ci` runs these tests itself, so a variable the runner or the
    // stubs read must not leak in from the caller's environment.
    for name in [
        "SKIP_UPSTREAM_FETCH",
        "UPSTREAM_REF",
        "UPSTREAM_REMOTE",
        "UPSTREAM_URL",
        "STUB_FAIL",
        "STUB_NO_NEXTEST",
        "STUB_NO_REMOTE",
    ] {
        command.env_remove(name);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    let lines = fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    (output, lines)
}

#[test]
fn full_run_fetches_then_runs_every_gate_and_passes() {
    let dir = tempfile::tempdir().unwrap();
    let (output, lines) = run(dir.path(), &[], &[]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.ends_with("\n[repo-ci] PASS\n"), "{stdout}");
    assert!(stdout.contains("\n[repo-ci] bash scripts/run-python-parity-governance-tests.sh\n"));
    assert!(lines[1].contains(
        "fetch --no-tags --depth=1 upstream +abc123:refs/remotes/upstream/parity-reference"
    ));
    assert!(lines.iter().any(|l| l == "cargo nextest --version"));
    assert!(lines
        .iter()
        .any(|l| l == "cargo nextest run --locked --workspace --no-fail-fast"));
    assert_eq!(lines.len(), 27);
}

#[test]
fn a_missing_remote_is_added_and_missing_nextest_uses_plain_tests() {
    let dir = tempfile::tempdir().unwrap();
    let (output, lines) = run(
        dir.path(),
        &[],
        &[("STUB_NO_REMOTE", "1"), ("STUB_NO_NEXTEST", "1")],
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(
        lines[1].contains("remote add upstream https://github.com/NousResearch/hermes-agent.git")
    );
    assert!(lines.iter().any(|l| l == "cargo test --workspace"));
}

#[test]
fn the_flag_skips_the_fetch_and_reports_the_ignored_ref() {
    let dir = tempfile::tempdir().unwrap();
    let (output, lines) = run(
        dir.path(),
        // Repeating the flag is accepted, as the script accepted it.
        &["--skip-upstream-fetch", "--skip-upstream-fetch"],
        &[("UPSTREAM_REF", "x")],
    );
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout
        .starts_with("[repo-ci] skipping upstream fetch; using upstream/parity-reference as-is\n"));
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("UPSTREAM_REF is ignored"));
    assert!(lines.iter().all(|l| !l.starts_with("git ")));
}

#[test]
fn the_first_failing_step_stops_the_run_with_its_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let (output, lines) = run(dir.path(), &[], &[("STUB_FAIL", "generate-adapter-matrix")]);
    assert_eq!(output.status.code(), Some(9));
    assert!(lines.last().unwrap().ends_with("generate-adapter-matrix"));
    assert!(!String::from_utf8(output.stdout).unwrap().contains("PASS"));
}

#[test]
fn an_unknown_argument_exits_2_and_a_missing_tool_exits_127() {
    let dir = tempfile::tempdir().unwrap();
    let (output, lines) = run(dir.path(), &["--bogus"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(lines.is_empty());

    let bare = Command::new(env!("CARGO_BIN_EXE_hermes-parity-tools"))
        .args(["run-repo-ci", "--skip-upstream-fetch"])
        .env_clear()
        // Under coverage the child writes its profile where the caller says.
        .envs(Some("LLVM_PROFILE_FILE").zip(std::env::var_os("LLVM_PROFILE_FILE")))
        .env("PATH", dir.path().join("empty"))
        .output()
        .unwrap();
    assert_eq!(bare.status.code(), Some(127));
    assert!(String::from_utf8(bare.stderr)
        .unwrap()
        .contains("run-repo-ci: bash"));
}
