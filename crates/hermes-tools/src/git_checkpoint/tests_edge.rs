use super::tests::init_repo;
use super::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

#[test]
fn deletions_unborn_timeout_caps_and_symlink_guards() {
    let repo = init_repo();
    let limits = CheckpointLimits {
        max_retained_turns: 0,
        ..CheckpointLimits::default()
    };

    let non_repo = TempDir::new().expect("non-repo");
    assert!(matches!(
        capture_checkpoint(non_repo.path(), "s", "t", &[], &limits),
        Err(CheckpointError::NotAGitRepo)
    ));

    // Per-file, max_files and max_total_bytes capture caps.
    std::fs::write(repo.path().join("big.bin"), vec![b'x'; 64]).expect("big");
    let tight_file = CheckpointLimits {
        max_file_bytes: 16,
        ..CheckpointLimits::default()
    };
    assert!(matches!(
        capture_checkpoint(
            repo.path(),
            "s",
            "t1",
            &[PathBuf::from("big.bin")],
            &tight_file
        ),
        Err(CheckpointError::FileTooLarge { .. })
    ));
    let tight_count = CheckpointLimits {
        max_files: 0,
        ..CheckpointLimits::default()
    };
    assert!(matches!(
        capture_checkpoint(
            repo.path(),
            "s",
            "t1",
            &[PathBuf::from("a.txt")],
            &tight_count
        ),
        Err(CheckpointError::BudgetExceeded { .. })
    ));
    let tight_total = CheckpointLimits {
        max_total_bytes: 5,
        ..CheckpointLimits::default()
    };
    assert!(matches!(
        capture_checkpoint(
            repo.path(),
            "s",
            "t1",
            &[PathBuf::from("a.txt")],
            &tight_total
        ),
        Err(CheckpointError::BudgetExceeded { .. })
    ));

    // Directory target rejected during capture and restore.
    std::fs::create_dir_all(repo.path().join("subdir")).expect("mkdir");
    assert!(matches!(
        capture_checkpoint(repo.path(), "s", "t1", &[PathBuf::from("subdir")], &limits),
        Err(CheckpointError::SymlinkOrSpecialFile(_))
    ));

    // Nested creation, deletion diff, and restore recreating parent dirs.
    std::fs::create_dir_all(repo.path().join("nested/dir")).expect("mkdir");
    std::fs::write(repo.path().join("nested/dir/c.txt"), "nested\n").expect("write c");
    let cp1 = capture_checkpoint(
        repo.path(),
        "s",
        "t1",
        &[PathBuf::from("nested/dir/c.txt")],
        &limits,
    )
    .expect("cp1");
    std::fs::remove_dir_all(repo.path().join("nested")).expect("rm nested");
    let cp2 = capture_checkpoint(
        repo.path(),
        "s",
        "t2",
        &[PathBuf::from("nested/dir/c.txt")],
        &limits,
    )
    .expect("cp2");
    let diff = diff_checkpoints(repo.path(), &cp1.ref_name, &cp2.ref_name, &limits).expect("diff");
    assert!(diff
        .iter()
        .any(|e| e.path == "nested/dir/c.txt" && e.status == DiffStatus::Deleted));

    assert!(matches!(
        restore_checkpoint(
            repo.path(),
            &cp1,
            None,
            None,
            &CheckpointLimits {
                max_file_bytes: 2,
                ..limits
            }
        ),
        Err(CheckpointError::FileTooLarge { .. })
    ));
    restore_checkpoint(repo.path(), &cp1, Some(&cp2.tree_oid), None, &limits).expect("restore");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("nested/dir/c.txt")).expect("read c"),
        "nested\n"
    );

    // Zero timeout fails closed.
    let zero_to = CheckpointLimits {
        command_timeout: std::time::Duration::from_nanos(0),
        ..CheckpointLimits::default()
    };
    assert!(matches!(
        capture_checkpoint(repo.path(), "s", "t3", &[], &zero_to),
        Err(CheckpointError::TimedOut)
    ));

    // Unborn repository captures cleanly.
    let unborn = TempDir::new().expect("unborn");
    assert!(Command::new("git")
        .current_dir(unborn.path())
        .args(["init", "-b", "main"])
        .status()
        .expect("init")
        .success());
    std::fs::write(unborn.path().join("first.txt"), "hello\n").expect("write");
    let cp_u = capture_checkpoint(
        unborn.path(),
        "su",
        "t1",
        &[PathBuf::from("first.txt")],
        &limits,
    )
    .expect("unborn");
    assert!(cp_u.head_oid.is_none());

    // Symlink / junction ancestor rejected.
    let link_target = repo.path().join("link_target");
    std::fs::create_dir(&link_target).expect("mkdir target");
    let link_path = repo.path().join("link_dir");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&link_target, &link_path).is_ok();
    #[cfg(windows)]
    let linked = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            link_path.to_str().unwrap(),
            link_target.to_str().unwrap(),
        ])
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(linked);
    assert!(matches!(
        validate_rel_path(repo.path(), Path::new("link_dir/file.txt")),
        Err(CheckpointError::SymlinkOrSpecialFile(_))
    ));
}

#[test]
fn internal_parsers_stdout_budget_corrupt_head_and_restore_edge_guards() {
    let repo = init_repo();
    let limits = CheckpointLimits::default();

    // Clean capture exercises empty-path submodule fast path.
    let clean = capture_checkpoint(repo.path(), "s-ed", "t0", &[], &limits).expect("clean");
    assert!(clean.captured_paths.is_empty());

    // Diff with hex tree OIDs + non-existent valid checkpoint ref -> GitFailed.
    let same =
        diff_checkpoints(repo.path(), &clean.tree_oid, &clean.tree_oid, &limits).expect("oid");
    assert!(same.is_empty());
    assert!(matches!(
        diff_checkpoints(
            repo.path(),
            "refs/reformed-checkpoints/no/such",
            &clean.tree_oid,
            &limits
        ),
        Err(CheckpointError::GitFailed(_))
    ));

    // Malformed ls-files / ls-tree entries & non-UTF-8 paths rejected.
    assert!(capture::parse_ls_files_stage_z(b"notab\0").is_err());
    assert!(capture::parse_ls_files_stage_z(b"100644 oid 0\t\xff\xfe\0").is_err());
    assert!(capture::parse_ls_tree_r_z(b"notab\0").is_err());
    assert!(capture::parse_ls_tree_r_z(b"100644 blob oid\t\xff\xfe\0").is_err());

    // ls-tree entry parser rejects submodules (160000) and symlinks (120000).
    let oid = "a".repeat(40);
    assert!(matches!(
        restore::parse_ls_tree_entry(format!("160000 commit {oid}\tsub").as_bytes(), "sub"),
        Err(CheckpointError::SubmoduleUnsupported(_))
    ));
    assert!(matches!(
        restore::parse_ls_tree_entry(format!("120000 blob {oid}\tlnk").as_bytes(), "lnk"),
        Err(CheckpointError::SymlinkOrSpecialFile(_))
    ));

    // Bounded stdout cap fails closed.
    let hooks = limits::empty_hooks_dir().expect("hooks");
    let mut cmd = limits::hardened_git_cmd(repo.path(), hooks.path(), None).expect("cmd");
    cmd.args(["rev-parse", "HEAD"]);
    assert!(matches!(
        limits::run_git_bounded(
            cmd,
            None,
            std::time::Instant::now() + limits.command_timeout,
            4
        ),
        Err(CheckpointError::BudgetExceeded { .. })
    ));

    // Non-existent worktree_root exercises canonical_eq fallback.
    let mut missing_wt = clean.clone();
    missing_wt.worktree_root = repo.path().join("does-not-exist-wt");
    assert!(matches!(
        restore_checkpoint(repo.path(), &missing_wt, None, None, &limits),
        Err(CheckpointError::ProvenanceMismatch(_))
    ));

    // Restore of already-absent path is a clean no-op; directory at destination is rejected.
    let absent_paths = vec![PathBuf::from("never-existed.txt")];
    let noop =
        restore_checkpoint(repo.path(), &clean, None, Some(&absent_paths), &limits).expect("noop");
    assert_eq!(noop, vec!["never-existed.txt"]);

    std::fs::remove_file(repo.path().join("a.txt")).expect("rm a");
    std::fs::create_dir(repo.path().join("a.txt")).expect("mkdir a");
    assert!(matches!(
        restore_checkpoint(
            repo.path(),
            &clean,
            Some(&clean.tree_oid),
            Some(&[PathBuf::from("a.txt")]),
            &limits
        ),
        Err(CheckpointError::SymlinkOrSpecialFile(_))
    ));
    assert!(matches!(
        restore_checkpoint(
            repo.path(),
            &clean,
            None,
            Some(&[PathBuf::from("a.txt")]),
            &limits
        ),
        Err(CheckpointError::SymlinkOrSpecialFile(_))
    ));
    std::fs::remove_dir(repo.path().join("a.txt")).expect("rmdir a");
    std::fs::write(repo.path().join("extra.txt"), "unexpected").expect("extra");
    assert!(matches!(
        restore_checkpoint(
            repo.path(),
            &clean,
            Some(&clean.tree_oid),
            Some(&[PathBuf::from("extra.txt")]),
            &limits
        ),
        Err(CheckpointError::WorkspaceDiverged)
    ));

    // Corrupt HEAD (neither commit nor symbolic ref) fails closed with GitFailed.
    let corrupt = init_repo();
    std::fs::write(corrupt.path().join(".git/HEAD"), "0".repeat(40)).expect("corrupt head");
    assert!(matches!(
        capture_checkpoint(corrupt.path(), "s", "t", &[], &limits),
        Err(CheckpointError::GitFailed(_))
    ));

    assert!(limits::validate_checkpoint_ref_or_oid("refs/reformed-checkpoints/a/b/c").is_err());

    // Cover non-NotFound IO errors and corrupt HEAD failing both rev-parse and symbolic-ref.
    assert!(matches!(
        capture::read_regular_bounded(repo.path(), "bad\0name", 1024),
        Err(CheckpointError::Io(_))
    ));
    let long_name = "x".repeat(300);
    assert!(matches!(
        validate_rel_path(repo.path(), Path::new(&long_name)),
        Err(CheckpointError::Io(_))
    ));
    let corrupt = init_repo();
    std::fs::write(
        corrupt.path().join(".git").join("HEAD"),
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\n",
    )
    .expect("corrupt");
    assert!(matches!(
        capture_checkpoint(corrupt.path(), "sc", "t1", &[], &limits),
        Err(CheckpointError::GitFailed(_))
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = repo.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho ok\n").expect("write sh");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let cp_exec = capture_checkpoint(
            repo.path(),
            "s-exec",
            "t1",
            &[PathBuf::from("run.sh")],
            &limits,
        )
        .expect("cp_exec");
        // Mode-only change triggers WorkspaceDiverged on Unix.
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).expect("chmod2");
        assert!(matches!(
            restore_checkpoint(
                repo.path(),
                &cp_exec,
                Some(&cp_exec.tree_oid),
                None,
                &limits
            ),
            Err(CheckpointError::WorkspaceDiverged)
        ));
        // Unchecked restore restores executable bit without widening 0o600 files.
        restore_checkpoint(repo.path(), &cp_exec, None, None, &limits).expect("restore exec");
        let mode = std::fs::metadata(&script)
            .expect("meta")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);

        // Restrictive 0o600 file MUST NOT be widened to 0o644 on restore.
        let secret = repo.path().join("secret.txt");
        std::fs::write(&secret, "v1\n").expect("write secret");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600))
            .expect("chmod600");
        let cp_sec = capture_checkpoint(
            repo.path(),
            "s-perm",
            "t1",
            &[PathBuf::from("secret.txt")],
            &limits,
        )
        .expect("cp_sec");
        std::fs::write(&secret, "v2\n").expect("mutate secret");
        restore_checkpoint(repo.path(), &cp_sec, None, None, &limits).expect("restore sec");
        let sec_mode = std::fs::metadata(&secret)
            .expect("meta sec")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sec_mode, 0o600);
    }

    // Staged temp cleanup handles leftover regular files, rejects directory obstructions, and
    // removes the staged temp file when mode application fails.
    let stage_dir = tempfile::tempdir().expect("stage_dir");
    let stale_tmp = fs_ops::staged_temp_path(stage_dir.path(), "item.txt");
    std::fs::write(&stale_tmp, b"stale").expect("write stale tmp");
    fs_ops::cleanup_staged_temp(stage_dir.path(), "item.txt").expect("clean stale tmp");
    assert!(!stale_tmp.exists());

    std::fs::create_dir(&stale_tmp).expect("mkdir stale tmp");
    assert!(matches!(
        fs_ops::cleanup_staged_temp(stage_dir.path(), "item.txt"),
        Err(CheckpointError::SymlinkOrSpecialFile(_))
    ));
    std::fs::remove_dir(&stale_tmp).expect("rmdir stale tmp");

    let dest = stage_dir.path().join("item.txt");
    assert!(matches!(
        fs_ops::write_staged_atomic(stage_dir.path(), &dest, "item.txt", b"hello", |_| Err(
            CheckpointError::GitFailed("injected mode error".into())
        )),
        Err(CheckpointError::GitFailed(_))
    ));
    assert!(!stale_tmp.exists());
    assert!(!dest.exists());
}

#[test]
fn covers_restore_and_rollback_missing_paths_provenance_and_budget_edges() {
    use super::restore::verify_target_before_write;

    let repo = init_repo();
    let limits = CheckpointLimits::default();
    let base_cp = capture_checkpoint(repo.path(), "s-rb", "t0", &[], &limits).expect("base");

    // Restoring absent paths whose parent doesn't exist or file doesn't exist exercises None branches.
    let restored_absent = restore_checkpoint(
        repo.path(),
        &base_cp,
        None,
        Some(&[
            PathBuf::from("no-such-dir/missing.txt"),
            PathBuf::from("absent-root.txt"),
        ]),
        &limits,
    )
    .expect("restore absent paths");
    assert_eq!(restored_absent.len(), 2);

    // Build backup (same.txt = "v1") and target (same.txt = "v1", added.txt = "new-data").
    std::fs::write(repo.path().join("same.txt"), "v1").expect("same");
    let backup = capture_checkpoint(
        repo.path(),
        "s-rb",
        "backup",
        &[PathBuf::from("same.txt")],
        &limits,
    )
    .expect("backup");
    std::fs::write(repo.path().join("added.txt"), "new-data").expect("added");
    let target = capture_checkpoint(
        repo.path(),
        "s-rb",
        "target",
        &[PathBuf::from("same.txt"), PathBuf::from("added.txt")],
        &limits,
    )
    .expect("target");

    // Provenance verification failures on backup and target records.
    let mut bad_backup = backup.clone();
    bad_backup.commit_oid = "0".repeat(40);
    assert!(rollback_pending_checkpoint(
        repo.path(),
        &bad_backup,
        &target,
        &[PathBuf::from("same.txt")],
        &limits
    )
    .is_err());
    let mut bad_target = target.clone();
    bad_target.commit_oid = "0".repeat(40);
    assert!(rollback_pending_checkpoint(
        repo.path(),
        &backup,
        &bad_target,
        &[PathBuf::from("same.txt")],
        &limits
    )
    .is_err());

    // Oversized file error on backup lookup and target lookup during rollback.
    let tiny = CheckpointLimits {
        max_file_bytes: 1,
        ..CheckpointLimits::default()
    };
    assert!(rollback_pending_checkpoint(
        repo.path(),
        &backup,
        &target,
        &[PathBuf::from("same.txt")],
        &tiny
    )
    .is_err());
    let medium = CheckpointLimits {
        max_file_bytes: 3,
        ..CheckpointLimits::default()
    };
    assert!(rollback_pending_checkpoint(
        repo.path(),
        &backup,
        &target,
        &[PathBuf::from("added.txt")],
        &medium
    )
    .is_err());

    // verify_target_before_write detects divergence immediately before replacement.
    assert!(matches!(
        verify_target_before_write(&repo.path().join("added.txt"), "added.txt", None, 1024),
        Err(CheckpointError::WorkspaceDiverged)
    ));

    // Rollback with absent path (parent missing -> (None, None)), unchanged same.txt (skip),
    // and added.txt (present in target, absent in backup -> removed & parent synced).
    let rolled = rollback_pending_checkpoint(
        repo.path(),
        &backup,
        &target,
        &[
            PathBuf::from("no-such-dir/absent.txt"),
            PathBuf::from("same.txt"),
            PathBuf::from("added.txt"),
        ],
        &limits,
    )
    .expect("rollback");
    assert_eq!(rolled, vec!["added.txt".to_string()]);
    assert!(!repo.path().join("added.txt").exists());
    restore::remove_regular_if_exists(
        &repo.path().join("already-absent.txt"),
        "already-absent.txt",
    )
    .expect("absent file removal is a no-op");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("same.txt")).expect("same"),
        "v1"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = TempDir::new().expect("locked");
        std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o500))
            .expect("ro");
        assert!(matches!(
            fs_ops::ensure_parent_dirs_nofollow(locked.path(), "sub/file.txt", &[]),
            Err(CheckpointError::Io(_))
        ));
        std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o000))
            .expect("noaccess");
        assert!(matches!(
            fs_ops::cleanup_staged_temp(locked.path(), "item.txt"),
            Err(CheckpointError::Io(_))
        ));
        std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o700))
            .expect("restore");
    }
}
