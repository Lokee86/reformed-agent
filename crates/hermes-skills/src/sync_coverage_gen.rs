use super::*;
use tempfile::tempdir;

#[test]
fn write_manifest_replace_atomic_and_sync_collision_non_quiet() {
    assert!(write_manifest(Path::new(""), &BTreeMap::new()).is_err());

    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("SKILL.md"), "# Skill\n").unwrap();

    assert!(replace_dir_atomic(&src, Path::new("")).is_err());
    replace_dir_atomic(&src, &dst).unwrap();
    assert!(dst.join("SKILL.md").exists());

    // Rollback restores original dst and cleans staging if swapping staging into dst fails.
    let src_v2 = dir.path().join("src_v2");
    fs::create_dir_all(&src_v2).unwrap();
    fs::write(src_v2.join("SKILL.md"), "# Updated\n").unwrap();
    let mut call = 0usize;
    let rollback_err = replace_dir_atomic_with_rename(&src_v2, &dst, |from, to| {
        call += 1;
        if call == 2 {
            return Err(std::io::Error::other("simulated swap failure"));
        }
        fs::rename(from, to)
    });
    assert!(rollback_err.is_err());
    assert_eq!(
        fs::read_to_string(dst.join("SKILL.md")).unwrap(),
        "# Skill\n"
    );

    let bundled = dir.path().join("bundled");
    let optional = dir.path().join("optional");
    let skills = dir.path().join("skills");
    fs::create_dir_all(bundled.join("alpha")).unwrap();
    fs::write(
        bundled.join("alpha/SKILL.md"),
        "---\nname: alpha\n---\n# Bundled\n",
    )
    .unwrap();
    fs::create_dir_all(skills.join("alpha")).unwrap();
    fs::write(
        skills.join("alpha/SKILL.md"),
        "---\nname: alpha\n---\n# Local\n",
    )
    .unwrap();

    let cfg = SkillSyncConfig::new(bundled, optional, skills);
    let synced = sync_skills(&cfg, false).unwrap();
    assert_eq!(synced.collisions, vec!["alpha"]);
}

#[test]
fn optional_backfill_reset_missing_and_frontmatter_scan_edges() {
    let dir = tempdir().unwrap();
    let bundled = dir.path().join("bundled");
    let optional = dir.path().join("optional");
    let skills = dir.path().join("skills");
    fs::create_dir_all(bundled.join("beta")).unwrap();
    fs::write(
        bundled.join("beta/SKILL.md"),
        "---\nname: beta\n---\n# Beta\n",
    )
    .unwrap();
    fs::create_dir_all(optional.join("opt-a")).unwrap();
    fs::write(
        optional.join("opt-a/SKILL.md"),
        "---\nname: opt-a\n---\n# Opt A\n",
    )
    .unwrap();

    let cfg = SkillSyncConfig::new(bundled, optional, skills.clone());
    assert!(backfill_optional_provenance(&cfg).unwrap().is_empty());

    let reset = reset_bundled_skill(&cfg, "beta", true).unwrap();
    assert!(reset.ok);

    assert!(find_active_skill_dirs_by_frontmatter(&dir.path().join("missing"), "x").is_empty());

    let repair = restore_official_optional_skill(&cfg, "opt-a", true).unwrap();
    assert!(repair.ok);
    assert!(repair.backed_up.is_empty());
    assert!(skills.join("opt-a/SKILL.md").exists());
}

#[cfg(unix)]
#[test]
fn unix_copy_non_file_and_prune_delete_failure() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let dir = tempdir().unwrap();
    let src = dir.path().join("src-sock");
    let dst = dir.path().join("dst-sock");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("SKILL.md"), "# S\n").unwrap();
    let _sock = UnixListener::bind(src.join("s.sock")).unwrap();
    copy_dir_recursive(&src, &dst).unwrap();
    assert!(dst.join("SKILL.md").exists());

    let bundled = dir.path().join("bundled");
    let optional = dir.path().join("optional");
    let skills = dir.path().join("skills");
    fs::create_dir_all(bundled.join("gamma")).unwrap();
    fs::write(
        bundled.join("gamma/SKILL.md"),
        "---\nname: gamma\n---\n# Gamma\n",
    )
    .unwrap();
    let cfg = SkillSyncConfig::new(bundled, optional, skills.clone());
    sync_skills(&cfg, true).unwrap();

    fs::set_permissions(&skills, fs::Permissions::from_mode(0o555)).unwrap();
    let probe = skills.join(".write-probe");
    let write_blocked = fs::write(&probe, b"").is_err();
    let _ = fs::remove_file(&probe);
    let pruned = remove_pristine_bundled_skills(&cfg, false);
    fs::set_permissions(&skills, fs::Permissions::from_mode(0o755)).unwrap();
    let pruned = pruned.unwrap();
    assert!(
        !write_blocked
            || (pruned.skipped.len() == 1 && pruned.skipped[0].reason.contains("delete failed")),
        "{pruned:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_non_utf8_entries_are_skipped() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempdir().unwrap();
    let bad = dir.path().join(OsStr::from_bytes(b"bad\xffentry"));
    fs::create_dir_all(&bad).unwrap();
    fs::write(bad.join("f"), "x").unwrap();

    let _ = dir_hash(dir.path());
    assert!(discover_bundled_skills(dir.path()).is_empty());
    assert!(find_active_skill_dirs_by_frontmatter(dir.path(), "x").is_empty());
}
