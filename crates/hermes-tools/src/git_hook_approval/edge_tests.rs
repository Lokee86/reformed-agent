use std::fs;
use std::path::{Path, PathBuf};

use hermes_core::authority::PermissionMode;
use tempfile::TempDir;

use super::tests::{context, init_repo, write_hook};
use super::*;

#[test]
fn bare_repo_and_empty_or_directory_hooks_handled_safely() {
    let bare = TempDir::new().expect("bare");
    let status = git_command(context(bare.path()))
        .args(["init", "--bare", "-q"])
        .status()
        .expect("git init bare");
    assert!(status.success());
    let cfg = git_command(context(bare.path()))
        .args(["config", "core.hooksPath", "hooks"])
        .status()
        .expect("git config bare hooksPath");
    assert!(cfg.success());

    let hooks_dir = bare.path().join("hooks");
    fs::create_dir_all(hooks_dir.join("pre-push")).expect("dir named pre-push");
    let supervised = PermissionEnvelope::from_mode(PermissionMode::Supervised);
    // A directory is ambiguous, even if Git would skip it on this platform.
    assert!(matches!(
        evaluate_hook_approval(
            &supervised,
            context(bare.path()),
            1,
            GitHookOperation::Push,
            vec![],
            vec![],
            None,
        ),
        HookApprovalDecision::DenyAmbiguous(_)
    ));

    // Empty core.hooksPath fails closed as ambiguous.
    let status = git_command(context(bare.path()))
        .args(["config", "core.hooksPath", ""])
        .status()
        .expect("git config empty");
    assert!(status.success());
    assert!(matches!(
        evaluate_hook_approval(
            &supervised,
            context(bare.path()),
            1,
            GitHookOperation::Push,
            vec![],
            vec![],
            None,
        ),
        HookApprovalDecision::DenyAmbiguous(_)
    ));

    // Cover ApiOnly candidate_hooks, short rev-parse, .git dir without worktree,
    // invalid .git/config, unset hooksPath default, bad hook path IO error and symlink hook.
    assert!(GitHookOperation::ApiOnly.candidate_hooks().is_empty());
    assert!(parse_rev_parse_dirs("only-one-line").is_err());

    let repo = init_repo();
    assert!(matches!(
        discover_hooks(context(&repo.path().join(".git")), GitHookOperation::Push),
        HookDiscoveryOutcome::Ambiguous(_)
    ));
    assert!(inspect_hook_file(Path::new("bad\0hook"), "pre-push").is_err());

    #[cfg(unix)]
    {
        let dangling = repo.path().join(".git").join("hooks").join("pre-push");
        std::os::unix::fs::symlink(repo.path().join("does-not-exist"), &dangling)
            .expect("dangling symlink");
        assert!(matches!(
            discover_hooks(context(repo.path()), GitHookOperation::Push),
            HookDiscoveryOutcome::Ambiguous(_)
        ));
        fs::remove_file(&dangling).unwrap();
    }
    let status = git_command(context(repo.path()))
        .args(["config", "--unset", "core.hooksPath"])
        .status()
        .unwrap();
    assert!(status.success());
    let found = match discover_hooks(context(repo.path()), GitHookOperation::Push) {
        HookDiscoveryOutcome::Verified(d) => Some(d),
        HookDiscoveryOutcome::Ambiguous(_) => None,
    }
    .expect("expected default hooks directory");
    assert_eq!(found.hooks_dir, found.repo_common_dir.join("hooks"));

    // Corrupt .git/config causes git config core.hooksPath to fail with non-1 exit status.
    let bad_cfg = init_repo();
    fs::write(bad_cfg.path().join(".git").join("config"), "[broken\n").expect("bad cfg");
    assert!(resolve_hooks_dir(context(bad_cfg.path()), bad_cfg.path(), bad_cfg.path()).is_err());
}

#[test]
fn configured_hooks_in_includes_and_relative_programs_are_refused() {
    let repo = init_repo();
    let ctx = context(repo.path());
    let include = repo.path().join("extra.config");
    fs::write(
        &include,
        "[hook \"local\"]\n event = post-rewrite\n command = false\n",
    )
    .unwrap();
    assert!(git_command(ctx)
        .args(["config", "include.path"])
        .arg(&include)
        .status()
        .unwrap()
        .success());
    assert!(matches!(
        discover_hooks(ctx, GitHookOperation::Commit),
        HookDiscoveryOutcome::Ambiguous(_)
    ));
    assert!(matches!(
        discover_hooks(
            GitContext {
                session_id: "first",
                git: Path::new("git"),
                ..ctx
            },
            GitHookOperation::Push
        ),
        HookDiscoveryOutcome::Ambiguous(_)
    ));
}

#[test]
fn retargeting_the_worktree_invalidates_an_unchanged_absolute_hook() {
    let repo = init_repo();
    let other = TempDir::new().unwrap();
    let hooks = repo.path().join(".git/hooks");
    write_hook(&hooks.join("pre-commit"), "#!/bin/sh\nexit 0\n");
    let set = |key: &str, value: &Path| {
        let status = git_command(context(repo.path()))
            .args(["config", key])
            .arg(value)
            .status()
            .unwrap();
        assert!(status.success());
    };
    set("core.hooksPath", &hooks);
    let evaluate = |token| {
        evaluate_hook_approval(
            &PermissionEnvelope::from_mode(PermissionMode::Supervised),
            context(repo.path()),
            7,
            GitHookOperation::Commit,
            vec![],
            vec![],
            token,
        )
    };
    let request = match evaluate(None) {
        HookApprovalDecision::RequireApproval(req) => Some(req),
        _ => None,
    }
    .expect("expected approval request");
    assert_eq!(request.worktree, Some(canonical(repo.path()).unwrap()));
    let receipt = request.approve_once();
    set("core.worktree", other.path());
    let changed = match evaluate(Some(receipt)) {
        HookApprovalDecision::StaleApproval(req) => Some(req),
        _ => None,
    }
    .expect("expected stale approval after changing core.worktree");
    assert_eq!(changed.worktree, Some(canonical(other.path()).unwrap()));
}

#[test]
fn bare_and_worktree_requests_with_identical_fields_have_distinct_digests() {
    let repo = init_repo();
    let canon = canonical(repo.path()).unwrap();
    let make = |worktree| HookApprovalRequest {
        session_id: "first".into(),
        session_generation: 7,
        git: PathBuf::from("/usr/bin/git"),
        cwd: canon.clone(),
        worktree,
        git_dir: canon.join(".git"),
        repo_common_dir: canon.join(".git"),
        operation: GitHookOperation::Commit,
        refs: vec![],
        args: vec![],
        hooks_dir: canon.join(".git/hooks"),
        hooks: vec![],
    };
    assert_ne!(
        make(None).binding_sha256(),
        make(Some(canon.clone())).binding_sha256()
    );
}

#[test]
fn linked_worktrees_and_trailing_spaces_are_distinct() {
    let repo = init_repo();
    let ctx = context(repo.path());
    assert!(git_command(ctx)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture"
        ])
        .status()
        .unwrap()
        .success());
    let other = TempDir::new().unwrap();
    let worktree = other.path().join("linked");
    assert!(git_command(ctx)
        .args(["worktree", "add", "--detach"])
        .arg(&worktree)
        .status()
        .unwrap()
        .success());
    let hooks = repo.path().join("shared hooks");
    write_hook(&hooks.join("post-rewrite"), "#!/bin/sh\nexit 0\n");
    assert!(git_command(ctx)
        .args(["config", "core.hooksPath"])
        .arg(&hooks)
        .status()
        .unwrap()
        .success());
    let request = |path: &Path| {
        match evaluate_hook_approval(
            &PermissionEnvelope::from_mode(PermissionMode::Supervised),
            context(path),
            7,
            GitHookOperation::Commit,
            vec![],
            vec!["--amend".into(), "-C".into(), "HEAD".into()],
            None,
        ) {
            HookApprovalDecision::RequireApproval(req) => Some(req),
            _ => None,
        }
        .expect("expected the rewrite hook")
    };
    let primary = request(repo.path());
    let linked = request(&worktree);
    assert_eq!(primary.hooks, linked.hooks);
    assert_eq!(primary.repo_common_dir, linked.repo_common_dir);
    assert_ne!(primary.git_dir, linked.git_dir);
    assert_ne!(primary.binding_sha256(), linked.binding_sha256());
    assert_eq!(
        single_path(&format!("{} \n", repo.path().display())).unwrap(),
        PathBuf::from(format!("{} ", repo.path().display()))
    );
    let malformed = format!("{0}\n{0}\ninvalid\n", repo.path().display());
    assert!(parse_rev_parse_dirs(&malformed).is_err());
    let ambiguous = format!("{0}\r\n{0}\nfalse\n", repo.path().display());
    assert!(parse_rev_parse_dirs(&ambiguous).is_err());
}

#[cfg(windows)]
#[test]
fn executable_alias_and_network_hooks_directory_are_ambiguous() {
    let repo = init_repo();
    let ctx = context(repo.path());
    let alias = repo.path().join(".git/hooks/pre-commit.exe");
    write_hook(&alias, "unused");
    assert!(matches!(
        discover_hooks(ctx, GitHookOperation::Commit),
        HookDiscoveryOutcome::Ambiguous(reason) if reason.contains("pre-commit.exe")
    ));
    fs::remove_file(alias).unwrap();
    assert!(git_command(ctx)
        .args(["config", "core.hooksPath", r"\\invalid.example\share\hooks"])
        .status()
        .unwrap()
        .success());
    assert!(resolve_hooks_dir(ctx, repo.path(), repo.path()).is_err());

    let target_dir = repo.path().join("hook-target-dir");
    fs::create_dir(&target_dir).unwrap();
    let junction = repo.path().join("hook-junction");
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&target_dir)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed");
    assert!(check_hooks_dir(&junction.join("hooks")).is_err());
}

#[cfg(windows)]
#[test]
fn windows_symlink_hook_file_is_rejected() {
    let repo = init_repo();
    let real_hook = repo.path().join("real-hook");
    write_hook(&real_hook, "#!/bin/sh\nexit 0\n");
    let link_hook = repo.path().join("link-hook");
    if let Err(err) = std::os::windows::fs::symlink_file(&real_hook, &link_hook) {
        assert!(
            err.raw_os_error() == Some(1314) && std::env::var_os("CI").is_none(),
            "symlink_file failed: {err}"
        );
        return;
    }
    assert!(inspect_hook_file(&link_hook, "pre-commit").is_err());
}

#[cfg(unix)]
#[test]
fn invalid_git_commands_and_unrepresentable_directories_fail_closed() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    let git = repo.path().join("not-git");
    fs::write(&git, "#!/bin/sh\nexit 2\n").unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o600)).unwrap();
    let ctx = GitContext {
        git: &git,
        ..context(repo.path())
    };
    assert!(matches!(
        discover_hooks(ctx, GitHookOperation::Commit),
        HookDiscoveryOutcome::Ambiguous(_)
    ));
    assert!(resolve_hooks_dir(ctx, repo.path(), repo.path()).is_err());
    assert!(inspect_hook_file(&git, "pre-commit").unwrap().is_none());
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(resolve_hooks_dir(ctx, repo.path(), repo.path()).is_err());

    let ambiguous = repo.path().join("line\nbreak");
    fs::create_dir(&ambiguous).unwrap();
    assert!(canonical(&ambiguous).is_err());
    let base = repo.path().canonicalize().unwrap();
    assert!(check_hooks_dir(&base.join("absent/hooks")).is_ok());
    assert!(check_hooks_dir(&base.join("x".repeat(8192))).is_err());
}

#[cfg(unix)]
#[test]
fn non_utf8_paths_links_and_pipes_are_refused() {
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;
    let repo = init_repo();
    let ctx = context(repo.path());
    let path = std::ffi::OsStr::from_bytes(b"bad-\xff");
    assert!(git_command(ctx)
        .args(["config", "core.hooksPath"])
        .arg(path)
        .status()
        .unwrap()
        .success());
    assert!(matches!(
        discover_hooks(ctx, GitHookOperation::Commit),
        HookDiscoveryOutcome::Ambiguous(_)
    ));
    let ordinary = repo.path().join("ordinary");
    write_hook(&ordinary, "#!/bin/sh\nexit 0\n");
    let link = repo.path().join("link");
    std::os::unix::fs::symlink(&ordinary, &link).unwrap();
    assert!(inspect_hook_file(&link, "pre-commit").is_err());
    let redirected = repo.path().join("redirected");
    std::os::unix::fs::symlink(repo.path().join(".git"), &redirected).unwrap();
    assert!(check_hooks_dir(&redirected.join("hooks")).is_err());
    assert!(check_hooks_dir(&repo.path().join("../hooks")).is_err());
    let fifo = repo.path().join("fifo");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    assert!(inspect_hook_file(&fifo, "pre-commit").is_err());
}
