use super::*;
use reliquary_archive::{ProjectRepositoryKind, ProjectRepositoryRef};
use std::{fs, path::Path, process::Command};

#[test]
fn git_object_ids_require_full_hex_without_revision_syntax() {
    for width in [40, 64] {
        let id = "Ab09".repeat(width / 4);
        crate::validate_object_id(&id, "invalid object").unwrap();
        for malformed in [
            id[..width - 1].to_owned(),
            format!("{id}0"),
            format!("{}^", &id[..width - 1]),
            format!("{}\n", &id[..width - 1]),
        ] {
            assert_eq!(
                crate::validate_object_id(&malformed, "invalid object").unwrap_err(),
                "invalid object",
                "{malformed:?}"
            );
        }
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn initialize_repo(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "user.name", "Project Environment Tests"]);
    git(
        root,
        &[
            "config",
            "user.email",
            "project-environment@example.invalid",
        ],
    );
    git(
        root,
        &[
            "config",
            "--local",
            "warlock.repositoryId",
            "snapshot-test-owner",
        ],
    );
    fs::create_dir_all(root.join("client/project")).unwrap();
    fs::write(root.join("client/project/tracked.txt"), b"base").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "initial"]);
}

#[test]
fn current_revision_and_tree_snapshot_preserve_head_and_user_index() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    initialize_repo(&root);
    let project = root.join("client/project");
    let expected = ProjectRepositoryRef {
        kind: ProjectRepositoryKind::Git,
        repository_id: "snapshot-test-owner".into(),
        project_path: "client/project".into(),
    };
    let before_head = git(&root, &["rev-parse", "HEAD"]);
    let before_index = git(&root, &["write-tree"]);
    let current = current_git_revision(&project, &expected).unwrap();
    assert_eq!(current.revision, before_head);

    let contents = [0, 1, 2, 255];
    let snapshot = snapshot_git_project_file(
        &project,
        &expected,
        "client/project/snapshots/evidence.bin",
        &contents,
    )
    .unwrap();
    assert_eq!(snapshot.repository, current.repository);
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), before_head);
    assert_eq!(git(&root, &["write-tree"]), before_index);

    let cat = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args([
            "cat-file",
            "blob",
            &format!(
                "{}:client/project/snapshots/evidence.bin",
                snapshot.revision
            ),
        ])
        .output()
        .unwrap();
    assert!(cat.status.success());
    assert_eq!(cat.stdout, contents);
    assert_eq!(
        git(
            &root,
            &["rev-parse", &format!("{}^{{tree}}", snapshot.revision)]
        ),
        snapshot.revision
    );
}

#[test]
fn root_project_snapshots_use_an_isolated_index_even_when_git_fails() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    initialize_repo(&root);
    let expected = ProjectRepositoryRef {
        kind: ProjectRepositoryKind::Git,
        repository_id: "snapshot-test-owner".into(),
        project_path: ".".into(),
    };
    let before = git(&root, &["write-tree"]);
    let snapshot = snapshot_git_project_file(&root, &expected, "notes.txt", b"local").unwrap();
    assert_eq!(snapshot.repository.project_path, ".");
    let dir = temporary_index_dir(&root.canonicalize().unwrap()).unwrap();
    let other = temporary_index_dir(&root.canonicalize().unwrap()).unwrap();
    assert_ne!(dir.path(), other.path());
    let other_index = other.path().join("index");
    fs::write(&other_index, b"another snapshot").unwrap();
    let index = plain_windows_path(&dir.path().join("index"));
    assert!(index.is_absolute());
    assert_eq!(resolve_git_path(&root, index.to_str().unwrap()), index);
    let error = snapshot_with_index(
        &root,
        "nonexistent-revision",
        "notes.txt",
        &snapshot.revision,
        &index,
    )
    .unwrap_err();
    assert!(error.contains("Git command failed:"));
    assert!(!index.exists());
    assert!(!index.with_extension("lock").exists());
    let error =
        snapshot_with_index(&root, "HEAD", "notes.txt", "invalid-blob", &index).unwrap_err();
    assert!(error.contains("Git command failed:"));
    assert!(!index.with_extension("lock").exists());
    assert!(index.exists());
    drop(dir);
    assert!(!index.parent().unwrap().exists());
    assert_eq!(fs::read(&other_index).unwrap(), b"another snapshot");
    let error =
        git_with_input(&root, &["hash-object", "-t", "invalid", "--stdin"], b"").unwrap_err();
    assert!(error.contains("Git command failed:"));
    assert_eq!(git(&root, &["write-tree"]), before);
}

#[test]
fn current_revision_and_snapshot_reject_wrong_repository_or_scope() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    initialize_repo(&root);
    let project = root.join("client/project");
    let mut expected = ProjectRepositoryRef {
        kind: ProjectRepositoryKind::Git,
        repository_id: "wrong-owner".into(),
        project_path: "client/project".into(),
    };
    assert!(
        current_git_revision(&project, &expected)
            .unwrap_err()
            .contains("identity does not match")
    );
    expected.repository_id = "snapshot-test-owner".into();
    // A pre-existing ref must prevent publishing a tree under that namespace.
    let head = git(&root, &["rev-parse", "HEAD"]);
    git(&root, &["update-ref", "refs/reliquary/snapshots", "HEAD"]);
    let error =
        snapshot_git_project_file(&project, &expected, "client/project/staged", b"x").unwrap_err();
    assert!(error.contains("Git command failed:"));
    assert_eq!(git(&root, &["rev-parse", "refs/reliquary/snapshots"]), head);
    assert!(
        snapshot_git_project_file(&project, &expected, "outside.txt", b"x")
            .unwrap_err()
            .contains("outside the associated project subtree")
    );
    for path in ["", "../outside", "/outside", "C:/outside", "client//file"] {
        assert!(
            validate_file_path(".", path)
                .unwrap_err()
                .contains("normalized")
        );
    }
    assert!(
        current_git_revision(&root.join("missing"), &expected)
            .unwrap_err()
            .contains("does not exist")
    );
    expected.kind = ProjectRepositoryKind::Lore;
    assert!(
        current_git_revision(&project, &expected)
            .unwrap_err()
            .contains("not backed by Git")
    );
    git(&root, &["config", "--local", REPOSITORY_ID_KEY, " "]);
    assert!(repository_id(&root).unwrap_err().contains("empty"));
    git(&root, &["config", "--local", "--unset", REPOSITORY_ID_KEY]);
    assert!(
        repository_id(&root)
            .unwrap_err()
            .contains("Git command failed")
    );
}
