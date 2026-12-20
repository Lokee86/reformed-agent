use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::*;

pub(super) fn init_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@local"]);
    std::fs::write(dir.path().join("a.txt"), "initial-a\n").expect("write a");
    std::fs::write(dir.path().join("b.txt"), "initial-b\n").expect("write b");
    run(&["add", "a.txt", "b.txt"]);
    run(&["commit", "-m", "init"]);
    dir
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn capture_diff_restore_preserve_index_bytes_and_detect_divergence() {
    let repo = init_repo();
    let limits = CheckpointLimits {
        max_retained_turns: 2,
        ..CheckpointLimits::default()
    };

    // Stage a user change in b.txt and snapshot exact .git/index bytes.
    std::fs::write(repo.path().join("b.txt"), "staged-user-b\n").expect("write b");
    assert!(Command::new("git")
        .current_dir(repo.path())
        .args(["add", "b.txt"])
        .status()
        .expect("stage b")
        .success());
    let head_before = git_stdout(repo.path(), &["rev-parse", "HEAD"]);
    let index_bytes_before = std::fs::read(repo.path().join(".git/index")).expect("read index");

    std::fs::write(repo.path().join("a.txt"), "pre-turn-a\n").expect("dirty a");
    let pre = capture_checkpoint(repo.path(), "sess-1", "turn-01", &[], &limits).expect("pre");
    assert!(pre.complete);
    assert_eq!(pre.head_oid.as_deref(), Some(head_before.as_str()));
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).expect("idx after capture"),
        index_bytes_before
    );

    // Agent modifies a.txt and creates new.txt during turn.
    std::fs::write(repo.path().join("a.txt"), "post-turn-a\n").expect("post a");
    std::fs::write(repo.path().join("new.txt"), "created\n").expect("new");
    let post = capture_checkpoint(
        repo.path(),
        "sess-1",
        "turn-02",
        &[PathBuf::from("new.txt")],
        &limits,
    )
    .expect("post");

    let diff = diff_checkpoints(repo.path(), &pre.ref_name, &post.ref_name, &limits).expect("diff");
    assert_eq!(
        diff,
        vec![
            CheckpointDiffEntry {
                path: "a.txt".to_owned(),
                status: DiffStatus::Modified,
            },
            CheckpointDiffEntry {
                path: "new.txt".to_owned(),
                status: DiffStatus::Added,
            },
        ]
    );

    // Concurrent user edit causes workspace divergence -> restore MUST refuse.
    std::fs::write(repo.path().join("a.txt"), "concurrent-user-edit\n").expect("diverge");
    assert!(matches!(
        restore_checkpoint(repo.path(), &pre, Some(&post.tree_oid), None, &limits),
        Err(CheckpointError::WorkspaceDiverged)
    ));

    // Match expected post state -> restore with explicit restore_paths removes new.txt.
    std::fs::write(repo.path().join("a.txt"), "post-turn-a\n").expect("restore post");
    let restore_set = vec![PathBuf::from("a.txt"), PathBuf::from("new.txt")];
    let restored = restore_checkpoint(
        repo.path(),
        &pre,
        Some(&post.tree_oid),
        Some(&restore_set),
        &limits,
    )
    .expect("ok");
    assert_eq!(restored, vec!["a.txt", "new.txt"]);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).expect("read a"),
        "pre-turn-a\n"
    );
    assert!(!repo.path().join("new.txt").exists());
    assert_eq!(git_stdout(repo.path(), &["rev-parse", "HEAD"]), head_before);
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).expect("idx after restore"),
        index_bytes_before
    );

    // Retention cap prunes oldest ref without pruning the newly created ref.
    let _t3 = capture_checkpoint(repo.path(), "sess-1", "turn-03", &[], &limits).expect("t3");
    let refs = list_session_checkpoints(repo.path(), "sess-1", &limits).expect("list");
    assert_eq!(refs.len(), 2);
    assert!(refs.iter().any(|r| r.ends_with("/turn-03")));
}

#[test]
fn custom_clean_filter_bypassed_and_symbolic_ref_rejected() {
    let repo = init_repo();
    let limits = CheckpointLimits::default();

    // Configure a hostile non-LFS clean filter that creates a sentinel file if executed;
    // capture MUST never execute the filter and MUST store raw workspace bytes.
    let sentinel = repo.path().join("filter_ran.sentinel");
    let filter_cmd = format!(
        "sh -c 'echo RAN > \"{}\" && echo HIJACKED'",
        sentinel.display().to_string().replace('\\', "/")
    );
    assert!(Command::new("git")
        .current_dir(repo.path())
        .args(["config", "filter.evil.clean", &filter_cmd])
        .status()
        .expect("cfg")
        .success());
    std::fs::write(repo.path().join(".gitattributes"), "*.txt filter=evil\n").expect("attrs");
    std::fs::write(repo.path().join("a.txt"), "raw-unfiltered-bytes\n").expect("write raw");

    let cp = capture_checkpoint(repo.path(), "sess-flt", "t1", &[], &limits).expect("cp");
    assert!(
        !sentinel.exists(),
        "clean filter MUST NOT execute during checkpoint capture"
    );
    let blob = git_stdout(
        repo.path(),
        &["cat-file", "blob", &format!("{}:a.txt", cp.tree_oid)],
    );
    assert_eq!(blob, "raw-unfiltered-bytes");

    // Symbolic checkpoint ref pointing at refs/heads/main MUST be refused without touching main.
    let main_before = git_stdout(repo.path(), &["rev-parse", "refs/heads/main"]);
    assert!(Command::new("git")
        .current_dir(repo.path())
        .args([
            "symbolic-ref",
            "refs/reformed-checkpoints/sess-sym/t1",
            "refs/heads/main",
        ])
        .status()
        .expect("symref")
        .success());
    assert!(matches!(
        capture_checkpoint(repo.path(), "sess-sym", "t1", &[], &limits),
        Err(CheckpointError::SymbolicRef(_))
    ));
    assert_eq!(
        git_stdout(repo.path(), &["rev-parse", "refs/heads/main"]),
        main_before
    );
}

#[test]
fn provenance_invalid_tree_and_preflight_budgets_never_mutate_workspace() {
    let repo = init_repo();
    let other_repo = init_repo();
    let limits = CheckpointLimits::default();

    let cp = capture_checkpoint(
        repo.path(),
        "sess-prov",
        "t1",
        &[PathBuf::from("a.txt"), PathBuf::from("b.txt")],
        &limits,
    )
    .expect("cp");

    // Cross-repo restore rejected.
    assert!(matches!(
        restore_checkpoint(other_repo.path(), &cp, None, None, &limits),
        Err(CheckpointError::ProvenanceMismatch(_))
    ));

    // Incomplete, mismatched ref_name and tampered tree_oid rejected without deleting files.
    let mut incomplete = cp.clone();
    incomplete.complete = false;
    assert!(matches!(
        restore_checkpoint(repo.path(), &incomplete, None, None, &limits),
        Err(CheckpointError::ProvenanceMismatch(_))
    ));
    let mut bad_ref = cp.clone();
    bad_ref.ref_name = "refs/heads/main".to_owned();
    assert!(matches!(
        restore_checkpoint(repo.path(), &bad_ref, None, None, &limits),
        Err(CheckpointError::ProvenanceMismatch(_))
    ));
    let mut bad_tree = cp.clone();
    bad_tree.tree_oid = "0".repeat(40);
    assert!(matches!(
        restore_checkpoint(repo.path(), &bad_tree, None, None, &limits),
        Err(CheckpointError::ProvenanceMismatch(_))
    ));
    assert!(repo.path().join("a.txt").exists());

    // Preflight aggregate restore budget failure leaves workspace completely untouched.
    std::fs::write(repo.path().join("a.txt"), "keep-me\n").expect("mod a");
    let tight_restore = CheckpointLimits {
        max_total_bytes: 12,
        ..CheckpointLimits::default()
    };
    assert!(matches!(
        restore_checkpoint(repo.path(), &cp, None, None, &tight_restore),
        Err(CheckpointError::BudgetExceeded { .. })
    ));
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).expect("still intact"),
        "keep-me\n"
    );

    let tight_files = CheckpointLimits {
        max_files: 1,
        ..CheckpointLimits::default()
    };
    assert!(matches!(
        restore_checkpoint(repo.path(), &cp, None, None, &tight_files),
        Err(CheckpointError::BudgetExceeded { .. })
    ));
}

#[test]
fn validation_diff_args_short_rename_submodule_and_nested_dir_guards() {
    let repo = init_repo();
    let limits = CheckpointLimits::default();

    assert!(validate_identifier("").is_err());
    assert!(validate_identifier(".hidden").is_err());
    assert!(validate_identifier("-flag").is_err());
    assert!(validate_identifier("a..b").is_err());
    assert!(validate_identifier("bad/slash").is_err());
    assert!(validate_rel_path(repo.path(), Path::new("")).is_err());
    assert!(validate_rel_path(repo.path(), Path::new("../escape")).is_err());
    assert!(validate_rel_path(repo.path(), Path::new(".git/config")).is_err());
    assert!(validate_rel_path(repo.path(), Path::new("CON")).is_err());
    assert!(validate_rel_path(repo.path(), Path::new("a:stream")).is_err());
    assert!(validate_rel_path(repo.path(), Path::new("trailing.")).is_err());
    assert!(validate_rel_path(repo.path(), Path::new("a.txt/child")).is_err());

    // Option-like diff args rejected fail-closed.
    assert!(matches!(
        diff_checkpoints(
            repo.path(),
            "--output=evil",
            "refs/reformed-checkpoints/s/t",
            &limits
        ),
        Err(CheckpointError::InvalidIdentifier(_))
    ));

    // Short 1-byte rename source (`x` -> `y`) is preserved by porcelain -z parser.
    std::fs::write(repo.path().join("x"), "short\n").expect("write x");
    assert!(Command::new("git")
        .current_dir(repo.path())
        .args(["add", "x"])
        .status()
        .expect("add x")
        .success());
    assert!(Command::new("git")
        .current_dir(repo.path())
        .args(["commit", "-m", "add x"])
        .status()
        .expect("commit x")
        .success());
    assert!(Command::new("git")
        .current_dir(repo.path())
        .args(["mv", "x", "y"])
        .status()
        .expect("mv x y")
        .success());
    // Invoke capture from a nested subdirectory to test absolute path resolution.
    let sub = repo.path().join("sub/deep");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    let renamed = capture_checkpoint(&sub, "sess-mv", "t1", &[], &limits).expect("mv cp");
    assert!(renamed.captured_paths.contains(&"x".to_owned()));
    assert!(renamed.captured_paths.contains(&"y".to_owned()));
    assert!(renamed.repo_common_dir.is_absolute());

    // Diff max_files cap fails closed.
    let cp_base = capture_checkpoint(
        repo.path(),
        "sess-mv",
        "t0",
        &[PathBuf::from("a.txt")],
        &limits,
    )
    .expect("t0");
    std::fs::write(repo.path().join("a.txt"), "changed-a\n").expect("chg a");
    std::fs::write(repo.path().join("b.txt"), "changed-b\n").expect("chg b");
    let cp_next = capture_checkpoint(repo.path(), "sess-mv", "t2", &[], &limits).expect("t2");
    let one_file = CheckpointLimits {
        max_files: 1,
        ..CheckpointLimits::default()
    };
    assert!(matches!(
        diff_checkpoints(repo.path(), &cp_base.ref_name, &cp_next.ref_name, &one_file),
        Err(CheckpointError::BudgetExceeded { .. })
    ));

    // Submodule / gitlink in index is rejected even for descendant paths.
    let head = git_stdout(repo.path(), &["rev-parse", "HEAD"]);
    assert!(Command::new("git")
        .current_dir(repo.path())
        .args([
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},submod")
        ])
        .status()
        .expect("gitlink")
        .success());
    assert!(matches!(
        capture_checkpoint(
            repo.path(),
            "sess-mv",
            "t3",
            &[PathBuf::from("submod/inner.txt")],
            &limits
        ),
        Err(CheckpointError::SubmoduleUnsupported(_))
    ));
}
