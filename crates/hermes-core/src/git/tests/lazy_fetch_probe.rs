/// A stand-in `git` that, like git before 2.45, rejects `--no-lazy-fetch`,
/// records each call in `log` and runs the real git after `prelude`.
#[cfg(unix)]
fn git_without_flag(dir: &Path, prelude: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let git = dir.join("git");
    let log = dir.join("calls.log");
    write_script(
        &git,
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n[ \"$1\" = --no-lazy-fetch ] && exit 129\n{prelude}exec git \"$@\"\n",
            log.display()
        ),
    );
    (git, log)
}

/// Ubuntu 24.04's git reports 2.43.0, has no `--no-lazy-fetch` and honours
/// `GIT_NO_LAZY_FETCH`: the probe measures that once per process.
#[cfg(unix)]
#[test]
fn a_git_that_honours_the_variable_without_the_flag_is_measured_once() {
    let dir = tempfile::tempdir().unwrap();
    let (git, log) = git_without_flag(dir.path(), "");
    for _ in 0..2 {
        assert_eq!(
            probe_lazy_fetch_guard(git.as_os_str()),
            Some(LazyFetchGuard::NoLazyFetchEnv)
        );
    }
    let calls = std::fs::read_to_string(log).unwrap();
    assert_eq!(calls.lines().filter(|l| l.contains(" clone ")).count(), 1);
}

/// A git that ignores the variable fetches the missing blob, so it keeps the
/// guard that refuses a promisor remote.
#[cfg(unix)]
#[test]
fn a_git_that_ignores_the_variable_keeps_the_promisor_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let (git, _) = git_without_flag(dir.path(), "unset GIT_NO_LAZY_FETCH\n");
    assert_eq!(
        probe_lazy_fetch_guard(git.as_os_str()),
        Some(LazyFetchGuard::NoPromisorRemote)
    );
}

/// A git older than 2.39.1 gets no guard and is not measured.
#[cfg(unix)]
#[test]
fn a_git_before_2_39_1_gets_no_guard_without_a_probe() {
    let dir = tempfile::tempdir().unwrap();
    let (git, log) = git_without_flag(dir.path(), "echo 'git version 2.30.0'; exit 0\n");
    assert_eq!(probe_lazy_fetch_guard(git.as_os_str()), None);
    let calls = std::fs::read_to_string(log).unwrap();
    assert_eq!(calls.lines().collect::<Vec<_>>(), ["--no-lazy-fetch version", "version"]);
}

/// A temporary directory that cannot be made reads as unmeasured.
#[test]
fn an_unusable_temp_dir_reads_as_not_honoured() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    assert!(!honours_no_lazy_fetch_env(
        std::ffi::OsStr::new("git"),
        &missing,
        GIT_SNAPSHOT_TIMEOUT
    ));
}

/// A git that cannot run reads as not honoured.
#[test]
fn a_git_that_cannot_run_reads_as_not_honoured() {
    let dir = tempfile::tempdir().unwrap();
    let git = dir.path().join("no-such-git");
    assert!(!honours_no_lazy_fetch_env(
        git.as_os_str(),
        dir.path(),
        GIT_SNAPSHOT_TIMEOUT
    ));
}

/// The real git, which honours the variable from 2.45.1 on or through a
/// backport, measures as honouring it. Each git command gets a minute: on a
/// loaded machine one can run past the snapshot's limit, which would read as
/// not honoured.
#[test]
fn the_installed_git_is_measured_from_a_partial_clone() {
    let dir = tempfile::tempdir().unwrap();
    let honoured = honours_no_lazy_fetch_env(
        std::ffi::OsStr::new("git"),
        dir.path(),
        Duration::from_secs(60),
    );
    if lazy_fetch_guard() == Some(LazyFetchGuard::Flag) {
        assert!(honoured);
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// With the measured guard a partial clone keeps its snapshot, and git runs
/// with `GIT_NO_LAZY_FETCH` set.
#[test]
fn a_promisor_remote_keeps_its_snapshot_under_the_measured_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    git(&repo, &["config", "remote.origin.promisor", "true"]);
    git(&repo, &["config", "extensions.partialClone", "origin"]);
    assert!(workspace_git(&repo, LazyFetchGuard::NoPromisorRemote).is_none());
    let command = workspace_git(&repo, LazyFetchGuard::NoLazyFetchEnv).unwrap().0;
    assert!(command
        .get_envs()
        .any(|(key, value)| key == "GIT_NO_LAZY_FETCH" && value == Some("1".as_ref())));
    assert!(!command.get_args().any(|arg| arg == "--no-lazy-fetch"));
}
