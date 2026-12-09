use super::*;
use reliquary_archive::{ProjectRepositoryKind, ProjectRepositoryRef};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-tmp")
            .join(format!(
                "git-snapshot-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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
    let temp = TestDirectory::new();
    let root = temp.0.join("repo");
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
fn current_revision_and_snapshot_reject_wrong_repository_or_scope() {
    let temp = TestDirectory::new();
    let root = temp.0.join("repo");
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
    assert!(
        snapshot_git_project_file(&project, &expected, "outside.txt", b"x")
            .unwrap_err()
            .contains("outside the associated project subtree")
    );
}

#[test]
fn rejects_non_git_missing_and_unnormalized_snapshot_targets() {
    let tmp = TestDirectory::new();
    let root = tmp.0.join("repo");
    fs::create_dir_all(&root).unwrap();
    initialize_repo(&root);

    let mut expected = ProjectRepositoryRef {
        kind: ProjectRepositoryKind::Lore,
        repository_id: "snapshot-test-owner".into(),
        project_path: ".".into(),
    };
    assert!(
        current_git_revision(&root, &expected)
            .unwrap_err()
            .contains("not backed by Git")
    );
    expected.kind = ProjectRepositoryKind::Git;
    assert!(
        current_git_revision(&root.join("missing"), &expected)
            .unwrap_err()
            .contains("not a directory")
    );
    assert_eq!(
        current_git_revision(&root, &expected)
            .unwrap()
            .repository
            .project_path,
        "."
    );
    for path in ["", "/absolute", "bad//path", "C:relative", "x/../y"] {
        assert!(
            snapshot_git_project_file(&root, &expected, path, b"x")
                .unwrap_err()
                .contains("not a normalized"),
            "{path}"
        );
    }
    git(&root, &["config", "--local", "warlock.repositoryId", ""]);
    assert!(
        current_git_revision(&root, &expected)
            .unwrap_err()
            .contains("identity is empty")
    );
}

#[cfg(windows)]
#[test]
fn git_snapshot_normalizes_extended_windows_paths() {
    for (input, expected) in [
        (r"\\?\UNC\server\share\file", r"\\server\share\file"),
        (r"\\?\C:\folder\file", r"C:\folder\file"),
        (r"C:\folder\file", r"C:\folder\file"),
    ] {
        assert_eq!(
            plain_windows_path(Path::new(input)),
            PathBuf::from(expected)
        );
    }
}

#[test]
fn snapshot_from_linked_worktree_uses_git_owned_index_path() {
    let tmp = TestDirectory::new();
    let root = tmp.0.join("repo");
    let linked = tmp.0.join("linked");
    fs::create_dir_all(&root).unwrap();
    initialize_repo(&root);
    git(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            "HEAD",
        ],
    );
    assert!(Path::new(&git(&linked, &["rev-parse", "--git-path", "index"])).is_absolute());
    let expected = ProjectRepositoryRef {
        kind: ProjectRepositoryKind::Git,
        repository_id: "snapshot-test-owner".into(),
        project_path: ".".into(),
    };

    let first = snapshot_git_project_file(&linked, &expected, "fixture.txt", b"snapshot").unwrap();
    let ref_name = format!("refs/reliquary/snapshots/{}.lock", first.revision);
    let lock = resolve_git_path(
        &linked,
        &git(&linked, &["rev-parse", "--git-path", &ref_name]),
    );
    fs::write(lock, b"occupied").unwrap();
    let error =
        snapshot_git_project_file(&linked, &expected, "fixture.txt", b"snapshot").unwrap_err();
    assert!(error.contains("Git command failed"));
    let store = temporary_index(&linked).unwrap();
    assert!(
        !fs::read_dir(store.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("project-snapshot-"))
    );
    assert_eq!(git(&linked, &["status", "--porcelain"]), "");
}

#[test]
fn real_git_failures_preserve_diagnostics_without_altering_the_index() {
    let tmp = TestDirectory::new();
    let root = tmp.0.join("repo");
    let outside = tmp.0.join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    initialize_repo(&root);
    assert!(
        git_output(&outside, &["rev-parse", "--show-toplevel"])
            .unwrap_err()
            .starts_with("Git command failed:")
    );

    fs::write(root.join("client/project/tracked.txt"), b"changed").unwrap();
    assert_eq!(
        git_output(&root, &["diff", "--quiet"]).unwrap_err(),
        "Git command failed"
    );
    let invalid_index = tmp.0.join("invalid.index");
    fs::write(&invalid_index, b"invalid index bytes").unwrap();
    assert!(
        git_output_with_index(&root, &["write-tree"], &invalid_index)
            .unwrap_err()
            .starts_with("Git command failed:")
    );

    let (data, fanout) = (0..1024)
        .find_map(|i| {
            let data = format!("unstored fixture {i}");
            let blob = git_with_input(&root, &["hash-object", "--stdin"], data.as_bytes()).unwrap();
            let fanout = root.join(".git/objects").join(&blob[..2]);
            (!fanout.exists()).then_some((data, fanout))
        })
        .expect("an unused object prefix in this disposable repository");
    fs::write(fanout, b"not a directory").unwrap();
    assert!(
        git_with_input(&root, &["hash-object", "-w", "--stdin"], data.as_bytes())
            .unwrap_err()
            .starts_with("Git command failed:")
    );
    assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "");
}

#[test]
fn rejects_invalid_object_ids_and_project_paths() {
    let msg = "Git returned an invalid snapshot tree identity";
    assert_eq!(
        checked_object_id("not an object ID".into(), msg).unwrap_err(),
        msg
    );
    assert_eq!(
        checked_object_id("f".repeat(64), msg).unwrap(),
        "f".repeat(64)
    );
    assert!(
        validate_project_path("bad//path")
            .unwrap_err()
            .contains("not normalized")
    );
}

#[cfg(unix)]
#[test]
fn malformed_git_outputs_fail_at_the_public_snapshot_boundary() {
    use std::{env, os::unix::fs::PermissionsExt};

    let tmp = TestDirectory::new();
    let root = tmp.0.join("repo");
    let shim_dir = tmp.0.join("shim");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&shim_dir).unwrap();
    initialize_repo(&root);
    let path = env::var_os("PATH").unwrap();
    let real_git = env::split_paths(&path)
        .map(|entry| entry.join("git"))
        .find(|candidate| candidate.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    let shim = shim_dir.join("git");
    fs::write(
        &shim,
        r#"#!/bin/sh
case "$FIXTURE_BAD_GIT:$3:$4" in
  revision:rev-parse:--verify) printf 'invalid revision\n'; exit 0 ;;
  blob:hash-object:-w) printf 'invalid blob\n'; exit 0 ;;
  tree:write-tree:) printf 'invalid tree\n'; exit 0 ;;
  index:update-index:--add) printf 'fixture index failure\n' >&2; exit 1 ;;
esac
exec "$FIXTURE_REAL_GIT" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let shim_path =
        env::join_paths(std::iter::once(shim_dir).chain(env::split_paths(&path))).unwrap();
    for (case, diagnostic) in [
        ("revision", "invalid current revision"),
        ("blob", "invalid file blob identity"),
        ("tree", "invalid snapshot tree identity"),
        ("index", "fixture index failure"),
    ] {
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "git_repository::tests::malformed_git_fixture_child",
                "--nocapture",
            ])
            .env("PATH", &shim_path)
            .env("FIXTURE_REAL_GIT", &real_git)
            .env("FIXTURE_BAD_GIT", case)
            .env("FIXTURE_BAD_GIT_ROOT", &root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{case}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(diagnostic),
            "{case}"
        );
    }
    assert_eq!(git(&root, &["status", "--porcelain"]), "");
}

#[cfg(unix)]
#[test]
fn malformed_git_fixture_child() {
    let Some(root) = std::env::var_os("FIXTURE_BAD_GIT_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let expected = ProjectRepositoryRef {
        kind: ProjectRepositoryKind::Git,
        repository_id: "snapshot-test-owner".into(),
        project_path: ".".into(),
    };
    let e = snapshot_git_project_file(&root, &expected, "fixture.txt", b"snapshot").unwrap_err();
    println!("{e}");
}
