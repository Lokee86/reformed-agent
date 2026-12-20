use std::fs;

use super::{
    list_anchored_dir_entries, read_anchored_regular_file, read_and_fingerprint_skill_dir,
    read_and_fingerprint_skill_under_root, AdmissionError, AnchoredDir, GitEntry,
    MAX_SKILL_DIR_COUNT, MAX_SKILL_DIR_DEPTH, MAX_SKILL_TOTAL_ENTRIES,
};
use crate::guard::MAX_SINGLE_SKILL_FILE_BYTES;

#[test]
fn enforces_exact_depth_dir_count_total_entries_and_case_insensitive_git_rejection() {
    // Case-insensitive .GIT rejection.
    let git_dir = tempfile::tempdir().unwrap();
    fs::write(git_dir.path().join("SKILL.md"), "# ok\n").unwrap();
    fs::create_dir(git_dir.path().join(".GIT")).unwrap();
    assert!(matches!(
        read_and_fingerprint_skill_dir(git_dir.path()),
        Err(AdmissionError::UnsafeFile(_))
    ));

    // Exact depth limit (16) passes; depth limit + 1 (17) fails.
    let depth_ok = tempfile::tempdir().unwrap();
    let mut cur = depth_ok.path().to_path_buf();
    for i in 0..MAX_SKILL_DIR_DEPTH {
        cur = cur.join(format!("d{i}"));
    }
    fs::create_dir_all(&cur).unwrap();
    fs::write(cur.join("SKILL.md"), "# ok\n").unwrap();
    assert!(read_and_fingerprint_skill_dir(depth_ok.path()).is_ok());

    let too_deep = cur.join("d_extra");
    fs::create_dir(&too_deep).unwrap();
    assert!(matches!(
        read_and_fingerprint_skill_dir(depth_ok.path()),
        Err(AdmissionError::BudgetExceeded(_))
    ));

    // Exact dir count limit (64) passes; limit + 1 (65) fails.
    let dirs_ok = tempfile::tempdir().unwrap();
    fs::write(dirs_ok.path().join("SKILL.md"), "# ok\n").unwrap();
    for i in 0..MAX_SKILL_DIR_COUNT {
        fs::create_dir(dirs_ok.path().join(format!("sub{i:03}"))).unwrap();
    }
    assert!(read_and_fingerprint_skill_dir(dirs_ok.path()).is_ok());
    fs::create_dir(dirs_ok.path().join("sub_overflow")).unwrap();
    assert!(matches!(
        read_and_fingerprint_skill_dir(dirs_ok.path()),
        Err(AdmissionError::BudgetExceeded(_))
    ));

    // Total entries limit + 1 (257) fails during enumeration (before unbounded allocation).
    let entries_over = tempfile::tempdir().unwrap();
    for i in 0..=MAX_SKILL_TOTAL_ENTRIES {
        fs::write(entries_over.path().join(format!("f{i:03}.txt")), "x").unwrap();
    }
    assert!(matches!(
        read_and_fingerprint_skill_dir(entries_over.path()),
        Err(AdmissionError::BudgetExceeded(_))
    ));

    // Oversized file rejected by bounded read.
    let big_dir = tempfile::tempdir().unwrap();
    fs::write(
        big_dir.path().join("SKILL.md"),
        vec![b'a'; MAX_SINGLE_SKILL_FILE_BYTES + 1],
    )
    .unwrap();
    assert!(matches!(
        read_and_fingerprint_skill_dir(big_dir.path()),
        Err(AdmissionError::BudgetExceeded(_))
    ));

    // Anchored traversal under root succeeds for clean nested skill.
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("cat").join("demo")).unwrap();
    fs::write(
        root.path().join("cat").join("demo").join("SKILL.md"),
        "# ok\n",
    )
    .unwrap();
    let anchored =
        read_and_fingerprint_skill_under_root(root.path(), &["cat", "demo"]).expect("anchored");
    assert_eq!(anchored.file_bytes("SKILL.md"), Some(&b"# ok\n"[..]));
    assert_eq!(anchored.files().len(), 1);

    // Empty skill directory rejected.
    let empty_dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        read_and_fingerprint_skill_dir(empty_dir.path()),
        Err(AdmissionError::InvalidInput(_))
    ));

    // Unsafe relative segments are rejected before any platform traversal.
    for bad_seg in [
        "", ".", "..", "/etc", "a/b", "a\\b", "C:foo", "x\0y", ".GIT", "con", "com1", "lpt1",
    ] {
        assert!(
            matches!(
                read_and_fingerprint_skill_under_root(root.path(), &[bad_seg]),
                Err(AdmissionError::UnsafeFile(_))
            ),
            "must reject segment {bad_seg:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn unix_anchored_traversal_rejects_symlinked_skill_or_category_ancestor() {
    use std::os::unix::fs::symlink;

    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("skills");
    let outside = base.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("SKILL.md"), "# escaped\n").unwrap();

    symlink(&outside, root.join("linked")).unwrap();
    assert!(matches!(
        read_and_fingerprint_skill_under_root(&root, &["linked"]),
        Err(AdmissionError::UnsafeFile(_))
    ));
}

#[cfg(windows)]
#[test]
fn windows_handle_anchored_traversal_rejects_junction_reparse_point() {
    use std::process::Command;

    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("skills");
    let outside = base.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("SKILL.md"), "# escaped\n").unwrap();

    let junction = root.join("linked");
    let status = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction.to_string_lossy(),
            &outside.to_string_lossy(),
        ])
        .status()
        .expect("mklink /J");
    assert!(status.success(), "mklink /J failed");

    assert!(matches!(
        read_and_fingerprint_skill_under_root(&root, &["linked"]),
        Err(AdmissionError::UnsafeFile(_))
    ));

    // Case-insensitive lookup matches normal Windows filesystem semantics and canonicalize_skill_id.
    fs::create_dir_all(root.join("MixedCase")).unwrap();
    fs::write(root.join("MixedCase").join("SKILL.md"), "# ok\n").unwrap();
    let ci_bundle =
        read_and_fingerprint_skill_under_root(&root, &["mixedcase"]).expect("case-insensitive");
    assert_eq!(ci_bundle.file_bytes("SKILL.md"), Some(&b"# ok\n"[..]));
}

#[test]
fn anchored_regular_file_and_dir_listing_enforce_bounds_and_segments() {
    let dir = tempfile::tempdir().unwrap();
    let spaced = dir.path().join("My App").join(".cursor").join("rules");
    fs::create_dir_all(&spaced).unwrap();
    fs::write(spaced.join("b.mdc"), "rule-b").unwrap();
    fs::write(spaced.join("a.mdc"), "rule-a").unwrap();
    fs::write(spaced.join("c.mdc"), "rule-c").unwrap();
    fs::write(spaced.join("big.txt"), "x".repeat(64)).unwrap();

    let got = read_anchored_regular_file(dir.path(), &["My App", ".cursor", "rules"], "a.mdc", 64)
        .unwrap();
    assert_eq!(got, b"rule-a");

    assert!(matches!(
        read_anchored_regular_file(dir.path(), &["My App", ".cursor", "rules"], "big.txt", 16),
        Err(AdmissionError::BudgetExceeded(_))
    ));
    assert!(read_anchored_regular_file(dir.path(), &[], "missing.md", 64).is_err());
    assert!(matches!(
        read_anchored_regular_file(dir.path(), &[".."], "a.mdc", 64),
        Err(AdmissionError::UnsafeFile(_))
    ));
    assert!(matches!(
        read_anchored_regular_file(dir.path(), &[".git"], "config", 64),
        Err(AdmissionError::UnsafeFile(_))
    ));
    assert!(matches!(
        read_anchored_regular_file(dir.path(), &[], "CON", 64),
        Err(AdmissionError::UnsafeFile(_))
    ));

    let listed = list_anchored_dir_entries(dir.path(), &["My App", ".cursor", "rules"], 2).unwrap();
    assert_eq!(listed, vec!["a.mdc", "b.mdc"]);
    assert!(list_anchored_dir_entries(dir.path(), &["missing"], 8).is_err());
    assert!(matches!(
        list_anchored_dir_entries(dir.path(), &[".."], 8),
        Err(AdmissionError::UnsafeFile(_))
    ));
}

#[test]
fn anchored_dir_chain_verifies_components_filters_regular_files_and_inspects_git() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let sub = base.join("ws").join("sub");
    fs::create_dir_all(sub.join("nested_dir")).unwrap();
    fs::write(sub.join("a.mdc"), "alpha").unwrap();
    fs::write(sub.join("b.mdc"), "beta").unwrap();

    // ParentDir component is rejected.
    let parent_path = std::path::PathBuf::from(format!(
        "{}{}..{}sub",
        sub.display(),
        std::path::MAIN_SEPARATOR,
        std::path::MAIN_SEPARATOR
    ));
    let parent_res = AnchoredDir::open_verified_chain(&parent_path);
    assert!(
        matches!(parent_res, Err(AdmissionError::UnsafeFile(_))),
        "expected UnsafeFile for {:?}, got {:?}",
        parent_path,
        parent_res.err()
    );

    let chain = AnchoredDir::open_verified_chain(&sub).unwrap();
    let leaf = chain.last().unwrap();
    assert_eq!(leaf.read_regular_file("a.mdc", 64).unwrap(), b"alpha");
    // list_regular_entries excludes subdirectories and sorts regular files.
    assert_eq!(
        leaf.list_regular_entries(10).unwrap(),
        vec!["a.mdc", "b.mdc"]
    );
    assert!(leaf.open_subdir("nested_dir").is_ok());
    assert!(matches!(leaf.inspect_git_entry(), GitEntry::Absent));

    // Directory .git entry + worktree regular file .git entry + open_gitdir_subdir.
    fs::create_dir(sub.join(".git")).unwrap();
    assert!(matches!(leaf.inspect_git_entry(), GitEntry::Directory(_)));
    assert!(leaf.open_gitdir_subdir(".git").is_ok());
    fs::remove_dir(sub.join(".git")).unwrap();

    fs::write(sub.join(".git"), "gitdir: ../real\n").unwrap();
    assert!(matches!(
        leaf.inspect_git_entry(),
        GitEntry::RegularFile(ref b) if b == b"gitdir: ../real\n"
    ));
}
