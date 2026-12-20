use super::*;
use tempfile::tempdir;

#[test]
fn trust_level_verdict_and_allow_decisions_cover_all_allow_paths() {
    assert_eq!(SkillTrustLevel::Builtin.as_str(), "builtin");
    assert_eq!(SkillScanVerdict::Safe.as_str(), "safe");

    for (trust, verdict) in [
        (SkillTrustLevel::Builtin, SkillScanVerdict::Dangerous),
        (SkillTrustLevel::Trusted, SkillScanVerdict::Safe),
        (SkillTrustLevel::Trusted, SkillScanVerdict::Caution),
        (SkillTrustLevel::Community, SkillScanVerdict::Safe),
        (SkillTrustLevel::AgentCreated, SkillScanVerdict::Safe),
        (SkillTrustLevel::AgentCreated, SkillScanVerdict::Caution),
    ] {
        let (allowed, reason) = should_allow_install(trust, verdict, 0, false);
        assert!(allowed);
        assert!(reason.contains(trust.as_str()));
        assert!(reason.contains(verdict.as_str()));
    }
}

#[test]
fn invisible_unicode_and_relaxed_rm_helpers_cover_branches() {
    assert!(contains_invisible_unicode("abc\u{202A}def"));
    assert!(contains_invisible_unicode("abc\u{2066}def"));

    assert!(!relaxed_rm_target_is_safe("   \"\"  "));
    assert!(!relaxed_rm_target_is_safe("/etc/hosts"));
    for safe_target in [
        "/var/tmp/work",
        "$TMPDIR/work",
        "${TMPDIR}/work",
        "./tmp/work",
        "tmp/work",
        "./.tmp/work",
        ".tmp/work",
        "./target/debug",
        "target/debug",
        "./dist/out",
        "dist/out",
        "./build/out",
        "build/out",
        "./.cache/items",
        ".cache/items",
        "./.pytest_cache/v",
        ".pytest_cache/v",
        "./__pycache__/mod",
        "__pycache__/mod",
    ] {
        assert!(relaxed_rm_target_is_safe(safe_target), "{safe_target}");
    }

    assert!(relaxed_rm_command_is_safe("rm ; && /tmp/scratch"));
}

#[test]
fn custom_blocked_patterns_and_urls_handle_non_match_and_invalid_regex() {
    let guard = SkillGuard::new(
        vec!["never_matches_xyz".to_string(), "[unclosed".to_string()],
        vec!["blocked\\.example".to_string(), "[unclosed".to_string()],
    );
    let skill = Skill {
        name: "clean-skill".to_string(),
        content: "# Clean\n1. Step one\n2. Step two\n".to_string(),
        category: None,
        description: None,
    };
    assert!(guard.validate_skill(&skill).is_ok());
    assert!(guard
        .validate_skill_url("https://allowed.example/ok")
        .is_ok());
}

#[test]
fn check_skill_structure_skips_unreadable_non_dir_path() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("not-a-dir.txt");
    fs::write(&file, "plain").unwrap();
    assert!(check_skill_structure(&file).is_empty());
}

#[cfg(unix)]
#[test]
fn scan_skill_dir_skips_symlinks_and_non_regular_entries() {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    let dir = tempdir().unwrap();
    let skill_dir = dir.path().join("sample-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    let target = skill_dir.join("SKILL.md");
    fs::write(&target, "---\nname: sample-skill\n---\n# Clean\n").unwrap();
    symlink(&target, skill_dir.join("link.md")).unwrap();
    let _sock = UnixListener::bind(skill_dir.join("s.sock")).unwrap();

    let report = scan_skill_dir(&skill_dir, "builtin");
    assert_eq!(report.verdict, SkillScanVerdict::Safe);
}
