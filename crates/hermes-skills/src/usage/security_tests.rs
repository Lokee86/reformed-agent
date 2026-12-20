//! Focused security regression tests for skill usage and lockfile confinement.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use tempfile::tempdir;

use super::{
    archive_skill, bump_use, forget, hub_installed_names, load_usage, read_skill_name_from_file,
    save_usage, usage_file, SkillUsageRecord,
};
use crate::store::{read_regular_file_bounded_no_follow, MAX_SKILL_META_BYTES};

fn link_file(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("symlink");
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(target, link)
        .expect("a symlink on Windows needs Developer Mode or an elevated shell");
}

fn two_records() -> String {
    let usage: BTreeMap<String, SkillUsageRecord> = ["kept-a", "kept-b"]
        .into_iter()
        .map(|name| (name.to_string(), SkillUsageRecord::default()))
        .collect();
    serde_json::to_string(&usage).expect("encode usage")
}

#[test]
fn usage_write_limit_includes_json_formatting_and_preserves_previous_records() {
    let dir = tempdir().unwrap();
    let usage = |len| BTreeMap::from([("a".repeat(len), SkillUsageRecord::default())]);
    let overhead = serde_json::to_vec_pretty(&usage(0)).unwrap().len();
    let name_len = MAX_SKILL_META_BYTES - overhead;
    let records = usage(name_len);
    save_usage(dir.path(), &records).unwrap();
    assert_eq!(load_usage(dir.path()), records);
    let before = fs::read(usage_file(dir.path())).unwrap();
    assert_eq!(before.len(), MAX_SKILL_META_BYTES);

    let records = usage(name_len + 1);
    assert!(serde_json::to_vec(&records).unwrap().len() < MAX_SKILL_META_BYTES);
    assert!(save_usage(dir.path(), &records).is_err());
    assert_eq!(fs::read(usage_file(dir.path())).unwrap(), before);
}

#[test]
fn skill_name_uses_the_directory_when_frontmatter_cannot_name_it() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("SKILL.md");
    let fallback = "garden-notes";
    assert_eq!(read_skill_name_from_file(&path, fallback), fallback);

    for raw in [
        "# Garden notes\n",
        "---\nname: garden\n",
        "---\nname: [\n---\n",
        "---\nname: '  '\n---\n",
    ] {
        fs::write(&path, raw).unwrap();
        assert_eq!(read_skill_name_from_file(&path, fallback), fallback);
    }

    fs::write(&path, "  ---\nname: '  garden-log  '\n---\n").unwrap();
    assert_eq!(read_skill_name_from_file(&path, fallback), "garden-log");
}

#[test]
fn invalid_usage_never_moves_a_skill() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let active = root.join("notes");
    let archived = root.join(".archive/notes");
    fs::create_dir(&active).unwrap();
    fs::write(active.join("SKILL.md"), "# notes").unwrap();
    let sidecar = usage_file(root);
    let oversized = format!("{}{}", two_records(), " ".repeat(MAX_SKILL_META_BYTES));
    fs::write(&sidecar, &oversized).unwrap();
    assert!(archive_skill(root, "notes").is_err());
    assert!(active.is_dir());
    assert!(!archived.exists());
    fs::write(&sidecar, "{}").unwrap();
    assert!(archive_skill(root, "notes").unwrap().0);
    fs::write(&sidecar, &oversized).unwrap();
    assert!(super::restore_skill(root, "notes").is_err());
    assert!(archived.is_dir());
    assert!(!active.exists());
    assert_eq!(fs::read_to_string(sidecar).unwrap(), oversized);
}

#[test]
fn archive_rolls_back_if_moving_the_skill_breaks_the_usage_link() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let active = root.join("notes");
    fs::create_dir(&active).unwrap();
    fs::write(active.join("SKILL.md"), "# notes").unwrap();
    let data = active.join("usage.json");
    fs::write(&data, two_records()).unwrap();
    link_file(&data, &usage_file(root));
    assert!(archive_skill(root, "notes").is_err());
    assert_eq!(fs::read_to_string(data).unwrap(), two_records());
    assert!(!root.join(".archive/notes").exists());
}

#[cfg(unix)]
#[test]
fn external_hub_directory_cannot_supply_a_lock() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("skills");
    assert_eq!(hub_installed_names(&root), Some(Default::default()));
    fs::create_dir(&root).unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("lock.json"), "{}").unwrap();
    std::os::unix::fs::symlink(outside, root.join(".hub")).unwrap();
    assert_eq!(hub_installed_names(&root), None);
    assert_notes_cannot_be_archived(&root);
}

#[cfg(unix)]
#[test]
fn linked_hub_install_protects_alias_target_and_declared_name_only_inside_root() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("skills");
    fs::create_dir_all(root.join(".hub")).unwrap();
    let lock = root.join(".hub/lock.json");
    fs::write(
        lock,
        r#"{"installed":[{"install_path":"garden"},{"install_path":"escape"}]}"#,
    )
    .unwrap();
    for (alias, target, name) in [
        ("garden", root.join("local"), "garden-display"),
        ("escape", dir.path().join("outside"), "outside-display"),
    ] {
        fs::create_dir(&target).unwrap();
        fs::write(target.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
        std::os::unix::fs::symlink(target, root.join(alias)).unwrap();
    }
    let names = hub_installed_names(&root).unwrap();
    assert_eq!(
        names,
        ["garden", "local", "garden-display"]
            .map(String::from)
            .into()
    );
}

#[test]
fn hub_installed_names_ignores_traversal_and_absolute_install_paths() {
    let root = tempdir().expect("tempdir");
    let skills = root.path().join("skills");
    let outside = root.path().join("outside");
    fs::create_dir_all(skills.join(".hub")).expect("create hub dir");
    fs::create_dir_all(&outside).expect("create outside dir");
    fs::write(
        outside.join("SKILL.md"),
        "---\nname: escaped-skill\n---\n# outside\n",
    )
    .expect("write outside skill");
    let abs = outside.to_string_lossy().replace('\\', "/");
    let lock_json =
        format!(r#"{{"installed":[{{"install_path":"../outside"}},{{"install_path":"{abs}"}}]}}"#);
    fs::write(skills.join(".hub").join("lock.json"), lock_json).expect("write lock.json");

    let names = hub_installed_names(&skills).expect("readable lock.json");
    assert!(!names.contains("outside"));
    assert!(!names.contains("escaped-skill"));
}

#[test]
fn bounded_reader_rejects_oversized_and_directory_paths() {
    let dir = tempdir().expect("tempdir");
    let big = dir.path().join("big.md");
    fs::write(&big, vec![b'a'; 65]).expect("write big file");
    assert!(read_regular_file_bounded_no_follow(&big, 64).is_err());
    assert!(read_regular_file_bounded_no_follow(dir.path(), 64).is_err());
    let ok = dir.path().join("ok.md");
    fs::write(&ok, b"ok").expect("write ok file");
    assert_eq!(
        read_regular_file_bounded_no_follow(&ok, 64).expect("read ok file"),
        "ok"
    );
}

#[test]
fn bounded_reader_rejects_symlink() {
    let dir = tempdir().expect("tempdir");
    let target = dir.path().join("target.md");
    let link = dir.path().join("link.md");
    fs::write(&target, b"secret").expect("write target");
    link_file(&target, &link);
    assert!(read_regular_file_bounded_no_follow(&link, 64).is_err());
}

#[test]
fn bounded_reader_reads_exactly_the_meta_limit_and_refuses_one_byte_more() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("SKILL.md");
    let at_limit = "a".repeat(MAX_SKILL_META_BYTES);
    fs::write(&path, &at_limit).expect("write file at limit");
    assert_eq!(
        read_regular_file_bounded_no_follow(&path, MAX_SKILL_META_BYTES).expect("read at limit"),
        at_limit
    );
    fs::write(&path, format!("{at_limit}a")).expect("write file over limit");
    assert!(read_regular_file_bounded_no_follow(&path, MAX_SKILL_META_BYTES).is_err());
}

#[test]
fn updates_refuse_an_unreadable_usage_file_and_keep_its_records() {
    let oversized = format!("{}{}", two_records(), " ".repeat(MAX_SKILL_META_BYTES));
    for body in [oversized, format!("{} not json", two_records())] {
        let dir = tempdir().expect("tempdir");
        let skills = dir.path();
        fs::write(usage_file(skills), &body).expect("write usage");

        assert!(bump_use(skills, "new").is_err());
        assert!(forget(skills, "kept-a").is_err());
        assert_eq!(fs::read_to_string(usage_file(skills)).expect("read"), body);
    }
}

#[test]
fn usage_link_inside_the_skills_folder_keeps_its_records_and_link() {
    let dir = tempdir().expect("tempdir");
    let skills = dir.path();
    let real = skills.join("dotfiles-usage.json");
    fs::write(&real, two_records()).expect("write usage");
    link_file(&real, &usage_file(skills));

    bump_use(skills, "new").expect("bump through an inner link");

    assert!(
        usage_file(skills).is_symlink(),
        "the usage link was replaced"
    );
    let names: Vec<String> = load_usage(skills).into_keys().collect();
    assert_eq!(names, ["kept-a", "kept-b", "new"]);
}

#[test]
fn usage_link_leaving_the_skills_folder_is_refused_and_left_alone() {
    let dir = tempdir().expect("tempdir");
    let skills = dir.path().join("skills");
    fs::create_dir_all(&skills).expect("create skills");
    let outside = dir.path().join("usage.json");
    fs::write(&outside, two_records()).expect("write usage");
    link_file(&outside, &usage_file(&skills));

    assert!(load_usage(&skills).is_empty());
    assert!(bump_use(&skills, "new").is_err());
    assert!(forget(&skills, "kept-a").is_err());
    assert!(save_usage(&skills, &BTreeMap::new()).is_err());
    assert_eq!(fs::read_to_string(&outside).expect("read"), two_records());

    let dangling = dir.path().join("missing.json");
    fs::remove_file(usage_file(&skills)).expect("remove link");
    link_file(&dangling, &usage_file(&skills));
    assert!(bump_use(&skills, "new").is_err());
    assert!(!dangling.exists(), "the update followed a dangling link");
}

#[test]
fn unreadable_protection_manifest_blocks_archiving() {
    let padding = " ".repeat(MAX_SKILL_META_BYTES);
    for (manifest, body) in [
        (".bundled_manifest", format!("notes:abc\n{padding}")),
        (
            ".hub/lock.json",
            format!(r#"{{"installed":[{{"name":"notes"}}]}}{padding}"#),
        ),
    ] {
        let dir = tempdir().expect("tempdir");
        let skills = dir.path();
        fs::create_dir_all(skills.join(".hub")).expect("create hub dir");
        fs::write(skills.join(manifest), body).expect("write manifest");
        assert_notes_cannot_be_archived(skills);
    }
}

#[test]
fn linked_protection_manifest_blocks_archiving() {
    let dir = tempdir().expect("tempdir");
    let skills = dir.path();
    let real = skills.join("lock-real.json");
    fs::write(&real, r#"{"installed":[{"name":"notes"}]}"#).expect("write lock");
    fs::create_dir_all(skills.join(".hub")).expect("create hub dir");
    link_file(&real, &skills.join(".hub").join("lock.json"));
    assert_notes_cannot_be_archived(skills);
}

fn assert_notes_cannot_be_archived(skills: &Path) {
    let skill = skills.join("notes");
    fs::create_dir_all(&skill).expect("create skill");
    fs::write(skill.join("SKILL.md"), "---\nname: notes\n---\n# body\n").expect("write");

    let (archived, message) = archive_skill(skills, "notes").expect("archive");
    assert!(!archived, "{message}");
    assert!(skill.join("SKILL.md").exists());
}
