use super::*;
use hermes_core::authority::PermissionMode;
use std::fs;
use std::process::Command;
use tempfile::TempDir;

pub(super) fn context(repo: &Path) -> GitContext<'_> {
    static GIT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let git = GIT.get_or_init(|| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .filter(|p| p.is_absolute())
            .map(|p| p.join(if cfg!(windows) { "git.exe" } else { "git" }))
            .find(|p| p.is_file())
            .expect("Git on PATH")
    });
    GitContext {
        session_id: "first",
        git,
        repo,
    }
}

// Apply to discovery as well as setup. Neither may depend on the user's Git configuration.
pub(super) fn isolate_git(cmd: &mut Command) {
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_TEMPLATE_DIR", "")
        .args(["-c", "commit.gpgSign=false"]);
}

pub(super) fn init_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let status = git_command(context(dir.path()))
        .args(["init", "-q"])
        .status()
        .expect("git init");
    assert!(status.success());
    fs::create_dir_all(dir.path().join(".git/hooks")).unwrap();
    let cfg = git_command(context(dir.path()))
        .args(["config", "core.hooksPath", ".git/hooks"])
        .status()
        .expect("git config hooksPath");
    assert!(cfg.success());
    dir
}

pub(super) fn write_hook(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create hook dir");
    }
    fs::write(path, body).expect("write hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod");
    }
}

#[test]
fn api_only_and_clean_repo_do_not_grant_execution() {
    let repo = init_repo();
    let supervised = PermissionEnvelope::from_mode(PermissionMode::Supervised);

    assert_eq!(
        evaluate_hook_approval(
            &supervised,
            context(repo.path()),
            1,
            GitHookOperation::ApiOnly,
            vec![],
            vec![],
            None
        ),
        HookApprovalDecision::NoGitRequested
    );

    assert_eq!(
        evaluate_hook_approval(
            &supervised,
            context(repo.path()),
            1,
            GitHookOperation::Push,
            vec!["refs/heads/main".into()],
            vec!["origin".into()],
            None
        ),
        HookApprovalDecision::NoHooksObserved
    );
}

#[test]
fn detects_hook_requires_one_shot_approval_and_invalidates_on_change_or_reuse() {
    let repo = init_repo();
    let hook_path = repo.path().join(".git").join("hooks").join("pre-push");
    write_hook(&hook_path, "#!/bin/sh\nexit 0\n");

    let supervised = PermissionEnvelope::from_mode(PermissionMode::Supervised);
    let auto_edits = PermissionEnvelope::from_mode(PermissionMode::AutoAcceptEdits);
    let auto_mode = PermissionEnvelope::from_mode(PermissionMode::Auto);
    let full = PermissionEnvelope::from_mode(PermissionMode::FullAccess);

    // Supervised, AutoAcceptEdits and Auto all require approval; FullAccess allows.
    let req = match evaluate_hook_approval(
        &supervised,
        context(repo.path()),
        7,
        GitHookOperation::Push,
        vec!["refs/heads/feature".into()],
        vec!["origin".into()],
        None,
    ) {
        HookApprovalDecision::RequireApproval(r) => r,
        other => panic!("expected RequireApproval, got {other:?}"),
    };
    assert_eq!(req.hooks.len(), 1);
    assert_eq!(req.hooks[0].name, "pre-push");
    assert_eq!(req.hooks[0].sha256.len(), 64);

    assert!(matches!(
        evaluate_hook_approval(
            &auto_edits,
            context(repo.path()),
            7,
            GitHookOperation::Push,
            vec!["refs/heads/feature".into()],
            vec!["origin".into()],
            None,
        ),
        HookApprovalDecision::RequireApproval(_)
    ));
    assert!(matches!(
        evaluate_hook_approval(
            &auto_mode,
            context(repo.path()),
            7,
            GitHookOperation::Push,
            vec!["refs/heads/feature".into()],
            vec!["origin".into()],
            None,
        ),
        HookApprovalDecision::RequireApproval(_)
    ));
    assert_eq!(
        evaluate_hook_approval(
            &full,
            context(repo.path()),
            7,
            GitHookOperation::Push,
            vec!["refs/heads/feature".into()],
            vec!["origin".into()],
            None,
        ),
        HookApprovalDecision::FullAccess
    );

    let check = |generation, reference: &str, arg: &str, token| {
        evaluate_hook_approval(
            &supervised,
            context(repo.path()),
            generation,
            GitHookOperation::Push,
            vec![reference.into()],
            vec![arg.into()],
            Some(token),
        )
    };
    let reference = "refs/heads/feature";
    let current = || match evaluate_hook_approval(
        &supervised,
        context(repo.path()),
        7,
        GitHookOperation::Push,
        vec![reference.into()],
        vec!["origin".into()],
        None,
    ) {
        HookApprovalDecision::RequireApproval(request) => request.approve_once(),
        other => panic!("expected a request, got {other:?}"),
    };
    assert!(matches!(
        evaluate_hook_approval(
            &supervised,
            GitContext {
                session_id: "other",
                ..context(repo.path())
            },
            7,
            GitHookOperation::Push,
            vec![reference.into()],
            vec!["origin".into()],
            Some(current()),
        ),
        HookApprovalDecision::StaleApproval(_)
    ));
    for option in [
        "-Celsewhere",
        "-ccore.hooksPath=other",
        "--config-env=key=VAR",
        "--git-dir=other",
    ] {
        assert!(matches!(
            check(7, reference, option, current()),
            HookApprovalDecision::DenyAmbiguous(_)
        ));
    }
    assert_eq!(
        check(7, reference, "origin", req.approve_once()),
        HookApprovalDecision::MatchedSnapshot
    );
    for (generation, name, arg) in [
        (8, reference, "origin"),
        (7, "other", "origin"),
        (7, reference, "other"),
    ] {
        assert!(matches!(
            check(generation, name, arg, current()),
            HookApprovalDecision::StaleApproval(_)
        ));
    }
    let token = current();
    write_hook(&hook_path, "#!/bin/sh\nexit 1\n");
    assert!(matches!(
        check(7, reference, "origin", token),
        HookApprovalDecision::StaleApproval(_)
    ));
    let token = current();
    fs::remove_file(&hook_path).unwrap();
    assert!(matches!(
        check(7, reference, "origin", token),
        HookApprovalDecision::StaleApproval(_)
    ));
}

#[test]
fn respects_relative_and_absolute_core_hooks_path_and_operations() {
    let repo = init_repo();
    let custom_rel = repo.path().join("custom-hooks");
    write_hook(&custom_rel.join("pre-commit"), "#!/bin/sh\nexit 0\n");

    let status = git_command(context(repo.path()))
        .args(["config", "core.hooksPath", "custom-hooks"])
        .status()
        .expect("git config");
    assert!(status.success());

    let supervised = PermissionEnvelope::from_mode(PermissionMode::Supervised);
    let decision = evaluate_hook_approval(
        &supervised,
        context(repo.path()),
        1,
        GitHookOperation::Commit,
        vec![],
        vec![],
        None,
    );
    match decision {
        HookApprovalDecision::RequireApproval(req) => {
            assert_eq!(req.hooks.len(), 1);
            assert_eq!(req.hooks[0].name, "pre-commit");
        }
        other => panic!("expected RequireApproval, got {other:?}"),
    }

    // Absolute core.hooksPath
    let abs_dir = TempDir::new().expect("abs hooks");
    write_hook(&abs_dir.path().join("post-checkout"), "#!/bin/sh\nexit 0\n");
    let status = git_command(context(repo.path()))
        .args([
            "config",
            "core.hooksPath",
            &abs_dir.path().to_string_lossy(),
        ])
        .status()
        .expect("git config abs");
    assert!(status.success());

    assert!(matches!(
        evaluate_hook_approval(
            &supervised,
            context(repo.path()),
            1,
            GitHookOperation::Checkout,
            vec![],
            vec![],
            None,
        ),
        HookApprovalDecision::RequireApproval(_)
    ));

    // Candidate hook lists for Merge, Rebase, OtherRefUpdate.
    assert!(GitHookOperation::Merge
        .candidate_hooks()
        .contains(&"pre-merge-commit"));
    assert!(GitHookOperation::Rebase
        .candidate_hooks()
        .contains(&"pre-rebase"));
    assert!(GitHookOperation::OtherRefUpdate
        .candidate_hooks()
        .contains(&"reference-transaction"));
    assert!(GitHookOperation::Commit
        .candidate_hooks()
        .contains(&"post-rewrite"));
    assert!(GitHookOperation::Rebase
        .candidate_hooks()
        .contains(&"post-index-change"));
    for op in [
        GitHookOperation::Commit,
        GitHookOperation::Push,
        GitHookOperation::Merge,
        GitHookOperation::Rebase,
        GitHookOperation::Checkout,
        GitHookOperation::OtherRefUpdate,
        GitHookOperation::ApiOnly,
    ] {
        assert!(!op.tag().is_empty());
    }
}

#[test]
fn ambiguous_repo_or_oversized_hook_denies_below_full_access() {
    let not_a_repo = TempDir::new().expect("not a repo");
    let supervised = PermissionEnvelope::from_mode(PermissionMode::Supervised);
    let full = PermissionEnvelope::from_mode(PermissionMode::FullAccess);

    assert!(matches!(
        evaluate_hook_approval(
            &supervised,
            context(not_a_repo.path()),
            1,
            GitHookOperation::Push,
            vec![],
            vec![],
            None,
        ),
        HookApprovalDecision::DenyAmbiguous(_)
    ));
    assert_eq!(
        evaluate_hook_approval(
            &full,
            context(not_a_repo.path()),
            1,
            GitHookOperation::Push,
            vec![],
            vec![],
            None,
        ),
        HookApprovalDecision::FullAccess
    );

    // Oversized hook rejected as ambiguous.
    let repo = init_repo();
    let hook_path = repo.path().join(".git").join("hooks").join("pre-push");
    fs::create_dir_all(hook_path.parent().expect("parent")).expect("mkdir");
    let big = vec![b'a'; (MAX_HOOK_BYTES as usize) + 1];
    fs::write(&hook_path, big).expect("write big");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&hook_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook_path, perms).expect("chmod");
    }
    assert!(matches!(
        evaluate_hook_approval(
            &supervised,
            context(repo.path()),
            1,
            GitHookOperation::Push,
            vec![],
            vec![],
            None,
        ),
        HookApprovalDecision::DenyAmbiguous(_)
    ));
}
