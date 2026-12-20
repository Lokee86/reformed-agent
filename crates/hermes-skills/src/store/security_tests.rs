//! Focused security regression tests for `FileSkillStore`.

use tempfile::tempdir;
use tokio::fs;

use super::{FileSkillStore, SkillError, SkillStore};

fn skill(name: &str, content: &str) -> hermes_core::types::Skill {
    hermes_core::types::Skill {
        name: name.to_string(),
        content: content.to_string(),
        category: None,
        description: None,
    }
}

#[tokio::test]
async fn oversized_skill_write_preserves_readable_file() {
    let root = tempdir().unwrap();
    let path = root.path().join("SKILL.md");
    const ONE_MIB: usize = 1_048_576;
    let mut bytes = vec![b'x'; ONE_MIB];
    super::write_skill_file_no_follow(&path, &bytes).unwrap();
    bytes.push(b'y');
    assert!(super::write_skill_file_no_follow(&path, &bytes).is_err());
    assert_eq!(fs::read(&path).await.unwrap(), &bytes[..ONE_MIB]);
}

#[tokio::test]
async fn oversized_skill_file_fails_load_and_is_skipped_by_list() {
    let root = tempdir().expect("tempdir");
    let store = FileSkillStore::new(root.path().to_path_buf());
    store
        .save(&skill("small", "fits"))
        .await
        .expect("save small");
    let skill_dir = root.path().join("giant");
    fs::create_dir_all(&skill_dir).await.expect("create dir");
    let header = b"---\nname: giant\n---\n";
    let mut bytes = Vec::with_capacity(crate::store::MAX_SKILL_META_BYTES + header.len() + 1);
    bytes.extend_from_slice(header);
    bytes.resize(crate::store::MAX_SKILL_META_BYTES + 1, b'x');
    fs::write(skill_dir.join("SKILL.md"), bytes)
        .await
        .expect("write giant skill");

    assert!(matches!(
        store.load("giant").await,
        Err(SkillError::Io(msg)) if msg.contains("maximum size")
    ));
    let names: Vec<String> = store
        .list()
        .await
        .expect("list skips the oversized skill")
        .into_iter()
        .map(|meta| meta.name)
        .collect();
    assert_eq!(names, ["small"]);
}

#[tokio::test]
async fn save_refuses_a_skill_file_that_is_a_directory() {
    let root = tempdir().expect("tempdir");
    fs::create_dir_all(root.path().join("folder").join("SKILL.md"))
        .await
        .expect("create dir");
    let store = FileSkillStore::new(root.path().to_path_buf());
    assert!(matches!(
        store.save(&skill("folder", "body")).await,
        Err(SkillError::Io(msg)) if msg.contains("not a regular file")
    ));
}

/// A linked `SKILL.md` is refused even inside the root, as the skill name
/// reader refuses it, so load and the name reader agree.
#[cfg(unix)]
#[tokio::test]
async fn linked_skill_file_inside_root_is_refused_like_the_name_reader() {
    let root = tempdir().expect("tempdir");
    let store = FileSkillStore::new(root.path().to_path_buf());
    store
        .save(&skill("notes", "body"))
        .await
        .expect("save notes");
    let alias = root.path().join("alias");
    fs::create_dir_all(&alias).await.expect("create alias");
    std::os::unix::fs::symlink(
        root.path().join("notes").join("SKILL.md"),
        alias.join("SKILL.md"),
    )
    .expect("symlink");

    assert!(store.load("alias").await.expect("load").is_none());
    assert_eq!(crate::usage::read_skill_name_from_dir(&alias), "alias");
    let metas = store.list().await.expect("list");
    assert_eq!(metas.iter().filter(|m| m.name == "notes").count(), 1);
}

#[tokio::test]
async fn run_blocking_io_reports_worker_panic_as_io_error() {
    let err = super::run_blocking_io::<(), _>("worker failed", || panic!("boom"))
        .await
        .expect_err("panic must map to SkillError::Io");
    assert!(matches!(err, SkillError::Io(msg) if msg.contains("worker failed")));
}

#[test]
fn skill_names_of_the_maximum_length_are_accepted() {
    let max = super::MAX_SKILL_NAME_LENGTH;
    assert!(super::validate_segment(&"a".repeat(max), "name", false).is_ok());
    assert!(super::validate_segment(&"a".repeat(max + 1), "name", false).is_err());
}

#[cfg(windows)]
#[tokio::test]
async fn save_and_contained_check_refuse_windows_junction_skill_file() {
    let root = tempdir().expect("root tempdir");
    let outside = tempdir().expect("outside tempdir");
    let skill_dir = root.path().join("junction-skill");
    fs::create_dir_all(&skill_dir).await.expect("create dir");
    let link = skill_dir.join("SKILL.md");
    let status = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(&link)
        .arg(outside.path())
        .stdout(std::process::Stdio::null())
        .status()
        .expect("mklink /J");
    assert!(status.success(), "mklink /J failed");

    let store = FileSkillStore::new(root.path().to_path_buf());
    assert!(matches!(
        store.save(&skill("junction-skill", "should not overwrite")).await,
        Err(SkillError::GuardViolation(msg)) if msg.contains("symlink")
    ));
    let canonical_root = fs::canonicalize(root.path()).await.expect("canonical root");
    assert_eq!(
        super::contained_skill_file(&skill_dir, &canonical_root)
            .await
            .expect("contained check"),
        None
    );
}

#[cfg(unix)]
async fn assert_save_refuses_symlink(target: &std::path::Path, name: &str, content: &str) {
    let root = tempdir().expect("root tempdir");
    let skill_dir = root.path().join(name);
    fs::create_dir_all(&skill_dir).await.expect("create dir");
    std::os::unix::fs::symlink(target, skill_dir.join("SKILL.md")).expect("symlink");

    let store = FileSkillStore::new(root.path().to_path_buf());
    assert!(matches!(
        store.save(&skill(name, content)).await,
        Err(SkillError::GuardViolation(msg)) if msg.contains("symlink")
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn save_refuses_existing_symlink_skill_file_and_keeps_target() {
    let outside = tempdir().expect("outside tempdir");
    let target = outside.path().join("target.txt");
    fs::write(&target, "original").await.expect("write target");

    assert_save_refuses_symlink(&target, "linked", "overwrite").await;
    assert_eq!(
        fs::read_to_string(&target).await.expect("read target"),
        "original"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn save_refuses_dangling_symlink_skill_file_without_creating_target() {
    let outside = tempdir().expect("outside tempdir");
    let target = outside.path().join("missing-target.txt");

    assert_save_refuses_symlink(&target, "dangling", "should not create").await;
    assert!(!target.exists());
}
