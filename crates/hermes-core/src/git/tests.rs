use super::*;

#[test]
fn only_git_2_39_1_or_later_gets_the_older_git_fallback() {
    for (version, expected) in [
        ("git version 2.39.1\n", true),
        ("git version 2.39.3 (Apple Git-146)\n", true),
        ("git version 2.40.0.rc0\n", true),
        ("git version 2.43.0.windows.1\n", true),
        ("git version 2.44.1\n", true),
        ("git version 3.0.0\n", true),
        ("git version 2.39.0\n", false),
        ("git version 2.39.0.56.g57e2c6ebbe\n", false),
        ("git version 2.34.1\n", false),
        ("git version 2.30.9\n", false),
        ("git version 2.39\n", false),
        ("git version unknown\n", false),
        ("2.44.1\n", false),
        ("", false),
    ] {
        assert_eq!(is_git_2_39_1_or_later(version), expected, "{version:?}");
    }
}

#[test]
fn git_config_booleans_follow_git_spelling_and_integer_rules() {
    for (value, expected) in [
        (None, Some(true)),
        (Some(&b"On"[..]), Some(true)),
        (Some(&b"YeS"[..]), Some(true)),
        (Some(&b"FALSE"[..]), Some(false)),
        (Some(&b""[..]), Some(false)),
        (Some(&b"0"[..]), Some(false)),
        (Some(&b"-22"[..]), Some(true)),
        (Some(&b"enabled"[..]), None),
        (Some(&b"\xff"[..]), None),
    ] {
        assert_eq!(parse_git_bool(value), expected, "{value:?}");
    }
}

#[test]
fn git_path_patterns_handle_ranges_negation_and_escaped_literals() {
    let cases: &[(&[u8], &[u8], bool, bool)] = &[
        (br"[A-Z][0-9]?", b"a3z", true, true),
        (br"[A-Z][0-9]?", b"a3z", false, false),
        (br"[^0-9]*", b"a13", false, true),
        (br"[!0-9]*", b"9ab", false, false),
        (br"[a\-c]", b"-", false, true),
        (br"[\]-\_]", b"_", false, true),
        (br"[[:lower:]]", b"A", true, true),
        (br"[[:lower:]]", b"A", false, false),
        (br"[[:unknown:]]", b"a", false, false),
        (br"[a-", b"a", false, false),
        (br"[a-c]", b"d", false, false),
        (br"ab\*", b"ab*", false, true),
        (br"ab\", b"ab", false, false),
        (br"a**c", b"ac", false, true),
    ];
    for &(pattern, text, ignore_case, expected) in cases {
        assert_eq!(
            wildmatch_segment(pattern, text, ignore_case),
            expected,
            "pattern {pattern:?}, input {text:?}, ignore_case={ignore_case}",
        );
    }
}

#[test]
fn git_metadata_paths_require_regular_nonempty_records() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join(".git");
    let common = root.path().join("commondir");
    let head = root.path().join("HEAD");

    std::fs::create_dir(&marker).unwrap();
    std::fs::create_dir(&common).unwrap();
    std::fs::create_dir(&head).unwrap();
    assert_eq!(read_gitfile(&marker), None);
    assert_eq!(resolve_commondir(root.path()), None);
    assert_eq!(parse_head_branch(&head), None);
    assert!(!is_valid_head(&head));

    std::fs::remove_dir(&marker).unwrap();
    std::fs::remove_dir(&common).unwrap();
    std::fs::remove_dir(&head).unwrap();
    std::fs::write(&marker, b"gitdir: \r\n").unwrap();
    std::fs::write(&common, b"\n").unwrap();
    assert_eq!(read_gitfile(&marker), None);
    assert_eq!(resolve_commondir(root.path()), None);

    std::fs::write(&head, b"ref:\t refs/heads/fixture\r\n").unwrap();
    assert_eq!(
        parse_head_branch(&head).as_deref(),
        Some(b"fixture".as_slice())
    );
    assert!(is_valid_head(&head));
}

#[test]
fn lexical_paths_resolve_components_without_losing_parent_paths() {
    assert_eq!(lexical_normalize(Path::new("./one/..")), PathBuf::from("."));
    assert_eq!(
        lexical_normalize(Path::new("../one/../two")),
        PathBuf::from("../two")
    );
    assert_eq!(
        lexical_normalize(Path::new("/../repo")),
        PathBuf::from("/repo")
    );
    assert_eq!(lexical_parent(Path::new("config")), PathBuf::new());
}

#[cfg(unix)]
#[test]
fn a_dangling_git_link_does_not_hide_a_bare_repository() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("bare");
    let nested = repo.join("nested");
    std::fs::create_dir_all(repo.join("objects")).unwrap();
    std::fs::create_dir(repo.join("refs")).unwrap();
    std::fs::write(repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir(&nested).unwrap();
    symlink("missing", repo.join(".git")).unwrap();
    symlink("missing", nested.join(".git")).unwrap();

    let dirs = find_git_dirs(&nested).unwrap().unwrap();
    let repo = std::fs::canonicalize(repo).unwrap();
    assert_eq!(dirs.git_dir, repo);
    assert_eq!(dirs.common_dir, repo);
}

#[cfg(unix)]
#[test]
fn an_unresolvable_common_directory_is_rejected() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    symlink("commondir", root.path().join("commondir")).unwrap();
    assert_eq!(resolve_commondir(root.path()), None);
}

/// A `git` that never answers `git version` must not hold up the caller.
#[cfg(unix)]
#[test]
fn a_stalled_git_version_probe_gives_no_guard_in_bounded_time() {
    let dir = tempfile::tempdir().unwrap();
    let git = dir.path().join("git");
    write_script(&git, "#!/bin/sh\nexec sleep 60\n");
    let started = Instant::now();
    assert_eq!(probe_lazy_fetch_guard(git.as_os_str()), None);
    assert!(started.elapsed() < 2 * GIT_SNAPSHOT_TIMEOUT + Duration::from_secs(5));
}

/// A process git leaves running can hold the output open after git exits.
#[cfg(unix)]
#[test]
fn output_held_open_after_exit_is_given_up_on() {
    let started = Instant::now();
    let output = output_within_timeout(
        Command::new("sh").args(["-c", "sleep 30 & exit 0"]),
        GIT_SNAPSHOT_TIMEOUT,
    );
    assert!(output.is_none());
    assert!(started.elapsed() < GIT_SNAPSHOT_TIMEOUT + Duration::from_secs(5));
}

/// A user name no machine has, so a lookup cannot find a home for it.
const USER: &str = "r2058-croft";

fn isolated_git_cmd() -> Command {
    #[cfg(windows)]
    const NULL_CONFIG: &str = "NUL";
    #[cfg(not(windows))]
    const NULL_CONFIG: &str = "/dev/null";
    let mut cmd = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_CONFIG)
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn git(repo: &Path, args: &[&str]) {
    let output = isolated_git_cmd()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// A new repository at `repo` that gets a command before any change.
fn new_repo(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q"]);
    assert!(workspace_git(repo, LazyFetchGuard::NoPromisorRemote).is_some());
}

/// Git expands a path that begins `~name` through `getpwnam`, which can
/// ask a directory service for the name the repository chose.
#[test]
fn a_user_name_in_the_repository_config_gets_no_command() {
    for (key, value) in [
        ("core.excludesFile".to_string(), format!("~{USER}/x")),
        (
            "core.hooksPath".to_string(),
            format!(":(optional)~{USER}/x"),
        ),
        ("mailmap.file".to_string(), format!("~{USER}")),
        ("include.path".to_string(), format!("~{USER}/x")),
        (format!("includeIf.gitdir:~{USER}/.path"), "x".to_string()),
        (format!("includeIf.gitdir/i:~{USER}/.path"), "x".to_string()),
        // Git tests the condition before it looks at the variable.
        (format!("includeIf.gitdir:~{USER}/.note"), "x".to_string()),
        (format!("includeIf.gitdir/i:~{USER}/.note"), "x".to_string()),
        (format!("includeIf.worktree:~{USER}/.path"), "x".to_string()),
        (
            format!("includeIf.worktree/i:~{USER}/.note"),
            "x".to_string(),
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        new_repo(&repo);
        git(&repo, &["config", &key, &value]);
        assert!(
            workspace_git(&repo, LazyFetchGuard::NoPromisorRemote).is_none(),
            "{key} = {value}"
        );
    }
}

#[test]
fn the_home_directory_is_not_a_user_name() {
    for value in ["~/x", "~"] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        new_repo(&repo);
        git(&repo, &["config", "core.excludesFile", value]);
        assert!(
            workspace_git(&repo, LazyFetchGuard::NoPromisorRemote).is_some(),
            "{value}"
        );
    }
}

/// Git reports a value from an included file under the scope of the
/// file that includes it.
#[test]
fn a_user_name_in_an_included_file_gets_no_command() {
    for (included, kept) in [
        (format!("[core]\n\texcludesFile = ~{USER}/x\n"), false),
        ("[core]\n\texcludesFile = ~/x\n".to_string(), true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        new_repo(&repo);
        std::fs::write(repo.join("shared.config"), &included).unwrap();
        // Relative to the directory of the file that includes it, `.git`.
        git(&repo, &["config", "include.path", "../shared.config"]);
        assert_eq!(
            workspace_git(&repo, LazyFetchGuard::NoPromisorRemote).is_some(),
            kept,
            "{included}"
        );
    }
}

/// A linked worktree reads the main repository's config.
#[test]
fn a_user_name_in_a_linked_worktree_s_config_gets_no_command() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    git(
        &repo,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let linked = tmp.path().join("linked");
    git(&repo, &["worktree", "add", "-q", linked.to_str().unwrap()]);
    assert!(workspace_git(&linked, LazyFetchGuard::NoPromisorRemote).is_some());
    git(
        &repo,
        &["config", "core.excludesFile", &format!("~{USER}/x")],
    );
    assert!(workspace_git(&linked, LazyFetchGuard::NoPromisorRemote).is_none());
}

/// With `extensions.worktreeConfig`, each worktree has a config of its
/// own, which git lists under the `worktree` scope.
#[test]
fn a_user_name_in_a_worktree_s_own_config_gets_no_command() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    git(
        &repo,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    git(&repo, &["config", "extensions.worktreeConfig", "true"]);
    let linked = tmp.path().join("linked");
    git(&repo, &["worktree", "add", "-q", linked.to_str().unwrap()]);
    git(
        &linked,
        &[
            "config",
            "--worktree",
            "core.excludesFile",
            &format!("~{USER}/x"),
        ],
    );
    assert!(workspace_git(&linked, LazyFetchGuard::NoPromisorRemote).is_none());
    assert!(workspace_git(&repo, LazyFetchGuard::NoPromisorRemote).is_some());
}

/// Writes an executable script through a child `sh`, so this process never
/// holds a write handle to it. A handle held here is copied into any child
/// another test thread forks meanwhile, and running the script whilst that
/// copy is open fails with ETXTBSY ('Text file busy').
#[cfg(unix)]
fn write_script(path: &Path, body: &str) {
    use std::io::Write;
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(r#"cat > "$1" && chmod 755 "$1""#)
        .arg("sh")
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

/// A `git` that records each call's arguments and runs the real one.
#[cfg(unix)]
fn recording_git(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let log = dir.join("calls.log");
    let spy = dir.join("git");
    write_script(
        &spy,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec git \"$@\"\n",
            log.display()
        ),
    );
    (spy, log)
}

/// The repository's own config, and the files it includes, are read
/// without git following an include, so git never expands a `~name`
/// include path or condition the repository chose.
#[cfg(unix)]
#[test]
fn git_does_not_follow_the_repository_s_includes_before_they_are_checked() {
    for (key, value) in [
        ("include.path".to_string(), format!("~{USER}/x")),
        (format!("includeIf.gitdir:~{USER}/.path"), "x".to_string()),
        // Reached through a plain include of a file that names the user.
        ("include.path".to_string(), "../shared.config".to_string()),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        new_repo(&repo);
        std::fs::write(
            repo.join("shared.config"),
            format!("[include]\n\tpath = ~{USER}/y\n"),
        )
        .unwrap();
        git(&repo, &["config", &key, &value]);
        let (spy, log) = recording_git(tmp.path());

        let command = workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote);

        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(command.is_none(), "{key} = {value}");
        assert!(
            !calls.lines().any(|call| call.contains("--includes")),
            "{key} = {value}: git followed the includes: {calls}"
        );
    }
}

/// A clean repository's includes, relative and nested, are checked and
/// the command is still given.
#[cfg(unix)]
#[test]
fn a_repository_with_clean_includes_still_gets_a_command() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    std::fs::write(repo.join("a.config"), "[include]\n\tpath = b.config\n").unwrap();
    std::fs::write(repo.join("b.config"), "[core]\n\texcludesFile = ~/x\n").unwrap();
    git(&repo, &["config", "include.path", "../a.config"]);
    let nested = repo.join("src");
    std::fs::create_dir_all(&nested).unwrap();

    assert!(workspace_git(&nested, LazyFetchGuard::NoPromisorRemote).is_some());
}

/// Each included file is listed once, however often it is included, so
/// a repository cannot multiply the listings.
#[cfg(unix)]
#[test]
fn an_include_named_many_times_is_listed_once() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    let fan = "[include]\n".to_string() + &"\tpath = next.config\n".repeat(8);
    std::fs::write(repo.join("first.config"), &fan).unwrap();
    std::fs::write(repo.join("next.config"), "[core]\n\tbare = false\n").unwrap();
    for _ in 0..8 {
        git(
            &repo,
            &["config", "--add", "include.path", "../first.config"],
        );
    }
    let (spy, log) = recording_git(tmp.path());

    let command = workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote);

    assert!(command.is_some());
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    let listings = calls
        .lines()
        .filter(|call| call.contains("--no-includes"))
        .count();
    assert_eq!(listings, 3, "{listings} listings: {calls}");
}

include!("tests/config_includes.rs");

include!("tests/repository_layout.rs");

include!("tests/config_edges.rs");

include!("tests/lazy_fetch_probe.rs");
