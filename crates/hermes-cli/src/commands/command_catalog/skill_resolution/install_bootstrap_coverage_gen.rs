use super::*;

use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

const BOOTSTRAP_ENV_KEYS: [&str; 3] = [
    "HERMES_SKILL_AUTO_BOOTSTRAP",
    "HERMES_SKILL_BOOTSTRAP_ASSUME_YES",
    "HERMES_SKILL_BOOTSTRAP_FORCE",
];

fn set_env(key: &str, value: Option<&str>) {
    match value {
        Some(v) => std::env::set_var(key, v),
        None => std::env::remove_var(key),
    }
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = BOOTSTRAP_ENV_KEYS
            .iter()
            .map(|k| (*k, std::env::var(k).ok()))
            .collect();
        for k in BOOTSTRAP_ENV_KEYS {
            set_env(k, None);
        }
        EnvGuard { saved, _lock: lock }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            set_env(k, v.as_deref());
        }
    }
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(f)
}

fn skill_md(frontmatter_extra: &str) -> Bytes {
    Bytes::from(format!(
        "---\nname: demo\ndescription: A demo skill\n{}---\n# Demo\n\nHello world.\n",
        frontmatter_extra
    ))
}

#[test]
fn install_skill_files_writes_files_and_replaces_existing() {
    if run_isolated("install_skill_files_writes_files_and_replaces_existing") {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let skills = tmp.path().join("skills");
    let stale_dir = skills.join("demo");
    std::fs::create_dir_all(&stale_dir).expect("create stale");
    std::fs::write(stale_dir.join("stale.txt"), "old").expect("write stale");

    let files = vec![
        ("SKILL.md".to_string(), skill_md("")),
        (
            "docs/notes.md".to_string(),
            Bytes::from_static(b"some notes"),
        ),
    ];
    let target = install_skill_files(&skills, "demo", &files).expect("install ok");
    assert_eq!(target, skills.join("demo"));
    assert!(target.join("SKILL.md").exists());
    assert_eq!(
        std::fs::read_to_string(target.join("docs/notes.md")).expect("read"),
        "some notes"
    );
    assert!(!target.join("stale.txt").exists());
}

#[test]
fn install_skill_files_requires_skill_md() {
    if run_isolated("install_skill_files_requires_skill_md") {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let skills = tmp.path().join("skills");
    let files = vec![(
        "README.md".to_string(),
        Bytes::from_static(b"# readme\nplain text"),
    )];
    let message = install_skill_files(&skills, "demo", &files)
        .expect_err("no SKILL.md")
        .to_string();
    assert!(
        message.contains("Skill bundle has no SKILL.md file"),
        "{message}"
    );
    assert!(!skills.join("demo").join("SKILL.md").exists());
}

#[test]
fn install_skill_files_rejects_unsafe_paths() {
    if run_isolated("install_skill_files_rejects_unsafe_paths") {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let skills = tmp.path().join("skills");
    let files = vec![
        ("SKILL.md".to_string(), skill_md("")),
        ("../escape.md".to_string(), Bytes::from_static(b"x")),
    ];
    let result = install_skill_files(&skills, "demo", &files);
    assert!(result.is_err());
    assert!(!skills.join("escape.md").exists());
}

#[test]
fn install_skill_files_keeps_the_installed_skill_when_a_bundle_is_refused() {
    if run_isolated("install_skill_files_keeps_the_installed_skill_when_a_bundle_is_refused") {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let skills = tmp.path().join("skills");
    let installed = skills.join("demo");
    std::fs::create_dir_all(&installed).expect("create installed");
    std::fs::write(installed.join("SKILL.md"), "installed").expect("write installed");

    for files in [
        vec![
            ("SKILL.md".to_string(), skill_md("")),
            ("../escape.md".to_string(), Bytes::from_static(b"x")),
        ],
        vec![("README.md".to_string(), Bytes::from_static(b"no skill"))],
        vec![("SKILL.md/child".to_string(), Bytes::from_static(b"x"))],
    ] {
        assert!(install_skill_files(&skills, "demo", &files).is_err());
        assert_eq!(
            std::fs::read_to_string(installed.join("SKILL.md")).expect("installed kept"),
            "installed"
        );
        let names: Vec<_> = std::fs::read_dir(&skills)
            .expect("read skills")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["demo"], "no staging folder is left behind");
    }
}

#[test]
fn install_skill_files_reports_a_skill_folder_it_cannot_create() {
    if run_isolated("install_skill_files_reports_a_skill_folder_it_cannot_create") {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let skills = tmp.path().join("skills");
    let files = vec![("SKILL.md".to_string(), skill_md(""))];
    assert!(install_skill_files(&skills, "missing-parent/demo", &files).is_err());
    assert_eq!(
        std::fs::read_dir(&skills).expect("read skills").count(),
        0,
        "no staging or backup folder is left behind"
    );
}

#[test]
fn swap_skill_dir_preserves_both_copies_when_the_installed_skill_cannot_move() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = tmp.path().join(".install-x");
    let target = tmp.path().join("demo");
    let backup = tmp.path().join(".install-x.old");
    for (directory, content) in [(&staging, "new"), (&target, "installed")] {
        std::fs::create_dir(directory).expect("create skill directory");
        std::fs::write(directory.join("SKILL.md"), content).expect("write skill");
    }

    let rename_attempts = std::cell::Cell::new(0);
    let error = swap_skill_dir(&staging, &target, &backup, |from, to| {
        rename_attempts.set(rename_attempts.get() + 1);
        assert_eq!((from, to), (target.as_path(), backup.as_path()));
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "fixture move denied",
        ))
    })
    .expect_err("cannot move installed skill");
    assert_eq!(rename_attempts.get(), 1);
    assert!(matches!(
        error,
        AgentError::Io(message)
            if message == "Failed to remove existing skill dir: fixture move denied"
    ));
    for (directory, expected) in [(&staging, "new"), (&target, "installed")] {
        let content = std::fs::read_to_string(directory.join("SKILL.md")).expect("skill intact");
        assert_eq!(content, expected);
    }
    assert!(!backup.exists());
}

#[tokio::test]
async fn locked_skill_sources_keep_source_specific_diagnostics() {
    if !crate::isolated_test_profile::enter(concat!(
        "commands::coverage_gen_commands_command_catalog_skill_resolution_install_bootstrap::",
        "locked_skill_sources_keep_source_specific_diagnostics",
    )) {
        return;
    }

    let proxy = reqwest::Proxy::all("http://127.0.0.1:0").expect("loopback proxy");
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .build()
        .expect("client");
    for (source, identifier, diagnostic) in [
        ("official", " ", "Missing official skill identifier"),
        (
            "skills.sh",
            "skills.sh/",
            "Missing skills.sh skill identifier.",
        ),
        (
            "skills-sh",
            "skills-sh/",
            "Missing skills.sh skill identifier.",
        ),
        (
            "tap",
            "calendar",
            "Skill 'calendar' not found in configured taps.",
        ),
        ("lobehub", "calendar", "LobeHub request failed:"),
        ("clawhub", "calendar", "ClawHub detail request failed:"),
        (
            "claude-marketplace",
            "calendar",
            "Claude marketplace request failed:",
        ),
        (
            "tap",
            "croft-manor/cabinet/skills/calendar",
            "GitHub request failed for croft-manor/cabinet:",
        ),
        (
            "github",
            "https://github.com/croft-manor/cabinet/tree/fixture/skills/calendar",
            "GitHub tree request failed:",
        ),
        (
            "github",
            "croft-manor/cabinet/skills/calendar",
            "GitHub request failed for croft-manor/cabinet:",
        ),
        (
            "github",
            "croft-manor/cabinet",
            "GitHub request failed for croft-manor/cabinet:",
        ),
        (
            "fixture-registry",
            "calendar",
            "Unknown hub source 'fixture-registry' for installed skill 'calendar'",
        ),
    ] {
        let entry: SkillHubInstalledEntry = serde_json::from_value(serde_json::json!({
            "name": "calendar",
            "source": source,
            "identifier": identifier,
            "trust_level": "builtin",
            "scan_verdict": "clean",
            "content_hash": "sha256:fixture",
            "install_path": "calendar",
            "installed_at": "2025-01-01T00:00:00Z",
            "updated_at": "2025-01-01T00:00:00Z"
        }))
        .expect("locked skill entry");

        let error = fetch_bundle_for_lock_entry(&client, &entry, &[])
            .await
            .expect_err("unresolvable skill");
        assert!(
            matches!(&error, AgentError::Config(message) if message.starts_with(diagnostic)),
            "{source} returned {error}"
        );
    }
}

#[test]
fn swap_skill_dir_restores_or_names_the_previous_skill_when_the_new_one_cannot_move_in() {
    if run_isolated(
        "swap_skill_dir_restores_or_names_the_previous_skill_when_the_new_one_cannot_move_in",
    ) {
        return;
    }

    for restore_fails in [false, true] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (staging, target, backup) = (
            tmp.path().join(".install-x"),
            tmp.path().join("demo"),
            tmp.path().join(".install-x.old"),
        );
        for (dir, text) in [(&staging, "new"), (&target, "installed")] {
            std::fs::create_dir_all(dir).expect("create dir");
            std::fs::write(dir.join("SKILL.md"), text).expect("write SKILL.md");
        }
        let refused = |from: &std::path::Path, to: &std::path::Path| {
            if from == staging || (restore_fails && from == backup) {
                Err(std::io::Error::other("refused"))
            } else {
                std::fs::rename(from, to)
            }
        };

        let message = swap_skill_dir(&staging, &target, &backup, refused)
            .expect_err("swap refused")
            .to_string();
        let kept = if restore_fails { &backup } else { &target };
        assert_eq!(
            std::fs::read_to_string(kept.join("SKILL.md")).expect("previous skill kept"),
            "installed"
        );
        assert_eq!(
            message.contains(&backup.display().to_string()),
            restore_fails,
            "{message}"
        );
    }
}

/// An installed skill holding a read-only folder with a file in it: moving it aside
/// works, removing it afterwards does not.
#[cfg(unix)]
fn install_a_skill_that_cannot_be_removed(skills: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let assets = skills.join("demo").join("assets");
    std::fs::create_dir_all(&assets).expect("create assets");
    std::fs::write(skills.join("demo").join("SKILL.md"), "installed").expect("write SKILL.md");
    std::fs::write(assets.join("a.txt"), "a").expect("write asset");
    std::fs::set_permissions(&assets, std::fs::Permissions::from_mode(0o555)).expect("chmod");
}

/// The `.install-*.old` folders left in `skills`, made writable again so the
/// temporary folder can be removed.
#[cfg(unix)]
fn leftover_backups(skills: &std::path::Path) -> Vec<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let backups: Vec<_> = std::fs::read_dir(skills)
        .expect("read skills")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "old"))
        .collect();
    for backup in &backups {
        std::fs::set_permissions(
            backup.join("assets"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod back");
    }
    backups
}

#[cfg(unix)]
#[test]
fn a_previous_skill_that_cannot_be_removed_is_named_and_the_install_still_succeeds() {
    if run_isolated(
        "a_previous_skill_that_cannot_be_removed_is_named_and_the_install_still_succeeds",
    ) {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let skills = tmp.path().join("swap");
    install_a_skill_that_cannot_be_removed(&skills);
    let staging = skills.join(".install-x");
    std::fs::create_dir_all(&staging).expect("create staging");
    std::fs::write(staging.join("SKILL.md"), "new").expect("write SKILL.md");
    let backup = skills.join(".install-x.old");
    let warning = swap_skill_dir(&staging, &skills.join("demo"), &backup, |from, to| {
        std::fs::rename(from, to)
    })
    .expect("swap succeeds");
    assert_eq!(leftover_backups(&skills), std::slice::from_ref(&backup));
    let warning = warning.expect("a warning");
    assert!(warning.contains(&backup.display().to_string()), "{warning}");
    assert_eq!(
        std::fs::read_to_string(skills.join("demo").join("SKILL.md")).expect("new skill"),
        "new"
    );

    let skills = tmp.path().join("skills");
    install_a_skill_that_cannot_be_removed(&skills);
    let files = vec![("SKILL.md".to_string(), skill_md(""))];
    let installed = install_skill_files(&skills, "demo", &files);
    assert_eq!(leftover_backups(&skills).len(), 1);
    assert_eq!(installed.expect("install succeeds"), skills.join("demo"));
}

#[test]
fn auto_bootstrap_enabled_respects_env() {
    if run_isolated("auto_bootstrap_enabled_respects_env") {
        return;
    }

    let _g = EnvGuard::new();
    assert!(skill_auto_bootstrap_enabled());
    set_env("HERMES_SKILL_AUTO_BOOTSTRAP", Some("0"));
    assert!(!skill_auto_bootstrap_enabled());
    set_env("HERMES_SKILL_AUTO_BOOTSTRAP", Some(" OFF "));
    assert!(!skill_auto_bootstrap_enabled());
    set_env("HERMES_SKILL_AUTO_BOOTSTRAP", Some("False"));
    assert!(!skill_auto_bootstrap_enabled());
    set_env("HERMES_SKILL_AUTO_BOOTSTRAP", Some("yes"));
    assert!(skill_auto_bootstrap_enabled());
}

#[test]
fn bootstrap_force_confirmed_respects_env() {
    if run_isolated("bootstrap_force_confirmed_respects_env") {
        return;
    }

    let _g = EnvGuard::new();
    assert!(!skill_bootstrap_force_confirmed());
    set_env("HERMES_SKILL_BOOTSTRAP_ASSUME_YES", Some(" Yes "));
    assert!(skill_bootstrap_force_confirmed());
    set_env("HERMES_SKILL_BOOTSTRAP_ASSUME_YES", Some("nope"));
    assert!(!skill_bootstrap_force_confirmed());
    set_env("HERMES_SKILL_BOOTSTRAP_ASSUME_YES", None);
    set_env("HERMES_SKILL_BOOTSTRAP_FORCE", Some("on"));
    assert!(skill_bootstrap_force_confirmed());
    set_env("HERMES_SKILL_BOOTSTRAP_FORCE", Some("off"));
    assert!(!skill_bootstrap_force_confirmed());
}

#[test]
fn collect_bootstrap_commands_handles_object_forms() {
    if run_isolated("collect_bootstrap_commands_handles_object_forms") {
        return;
    }

    let value = serde_json::json!({
        "command": "  pip install a  ",
        "commands": ["npm ci", 5, ""],
        "script": "setup.py",
        "scripts": ["a.py", "   ", "b.sh", 7]
    });
    let mut out = Vec::new();
    collect_bootstrap_commands_from_value(&value, &mut out);
    assert_eq!(
        out,
        vec![
            "pip install a".to_string(),
            "npm ci".to_string(),
            "python3 setup.py".to_string(),
            "python3 a.py".to_string(),
            "bash b.sh".to_string(),
        ]
    );
}

#[test]
fn collect_bootstrap_commands_ignores_other_values() {
    if run_isolated("collect_bootstrap_commands_ignores_other_values") {
        return;
    }

    let mut out = Vec::new();
    collect_bootstrap_commands_from_value(&serde_json::json!(42), &mut out);
    collect_bootstrap_commands_from_value(&serde_json::json!(null), &mut out);
    collect_bootstrap_commands_from_value(&serde_json::json!(true), &mut out);
    assert!(out.is_empty());

    collect_bootstrap_commands_from_value(&serde_json::json!({"script": "run.sh"}), &mut out);
    assert_eq!(out, vec!["bash run.sh".to_string()]);
}

#[test]
fn parse_skill_bootstrap_plan_dedups_commands() {
    if run_isolated("parse_skill_bootstrap_plan_dedups_commands") {
        return;
    }

    let files = vec![
        ("README.md".to_string(), Bytes::from_static(b"readme")),
        (
            "SKILL.md".to_string(),
            skill_md("bootstrap: pip install foo\nsetup: pip install foo\ninstall: npm ci\n"),
        ),
    ];
    let plan = parse_skill_bootstrap_plan(&files)
        .expect("parse ok")
        .expect("plan present");
    assert_eq!(
        plan.commands,
        vec!["pip install foo".to_string(), "npm ci".to_string()]
    );
}

#[test]
fn parse_skill_bootstrap_plan_returns_none_without_commands() {
    if run_isolated("parse_skill_bootstrap_plan_returns_none_without_commands") {
        return;
    }

    let files = vec![
        ("other.md".to_string(), Bytes::from_static(b"x")),
        ("SKILL.md".to_string(), skill_md("")),
    ];
    let plan = parse_skill_bootstrap_plan(&files).expect("parse ok");
    assert!(plan.is_none());
}

#[test]
fn parse_bootstrap_command_rejects_empty_and_long() {
    if run_isolated("parse_bootstrap_command_rejects_empty_and_long") {
        return;
    }

    let err = parse_bootstrap_command("   ").unwrap_err();
    assert!(matches!(err, AgentError::Config(_)));
    assert!(err.to_string().contains("cannot be empty"));

    let long = format!("pip {}", "a".repeat(2100));
    let err = parse_bootstrap_command(&long).unwrap_err();
    assert!(err.to_string().contains("too long"));
}

#[test]
fn parse_bootstrap_command_rejects_unparseable_and_empty_tokens() {
    if run_isolated("parse_bootstrap_command_rejects_unparseable_and_empty_tokens") {
        return;
    }

    let err = parse_bootstrap_command("pip install \"unterminated").unwrap_err();
    assert!(err.to_string().contains("Unable to parse"));

    let err = parse_bootstrap_command("# just a comment").unwrap_err();
    assert!(err.to_string().contains("no executable"));
}

#[cfg(unix)]
#[test]
fn parse_bootstrap_command_rejects_absolute_executable() {
    if run_isolated("parse_bootstrap_command_rejects_absolute_executable") {
        return;
    }

    let err = parse_bootstrap_command("/usr/bin/pip install x").unwrap_err();
    assert!(err.to_string().contains("must be relative"));
}

#[test]
fn parse_bootstrap_command_handles_python_script_and_allowlist() {
    if run_isolated("parse_bootstrap_command_handles_python_script_and_allowlist") {
        return;
    }

    let parsed = parse_bootstrap_command("scripts/setup.py --flag value").expect("ok");
    assert_eq!(parsed.executable, "python3");
    assert_eq!(
        parsed.args,
        vec![
            "scripts/setup.py".to_string(),
            "--flag".to_string(),
            "value".to_string()
        ]
    );
    assert_eq!(parsed.display, "scripts/setup.py --flag value");

    let err = parse_bootstrap_command("definitely-not-a-real-tool --x").unwrap_err();
    assert!(err.to_string().contains("not in the allowlist"));
}

#[cfg(unix)]
fn sh_command(script: &str) -> ParsedBootstrapCommand {
    ParsedBootstrapCommand {
        display: format!("sh -c {}", script),
        executable: "sh".to_string(),
        args: vec!["-c".to_string(), script.to_string()],
    }
}

#[cfg(unix)]
#[test]
fn execute_bootstrap_command_success_and_failures() {
    if run_isolated("execute_bootstrap_command_success_and_failures") {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();

    block_on(execute_bootstrap_command(dir, &sh_command("echo hello"))).expect("success");

    let err = block_on(execute_bootstrap_command(
        dir,
        &sh_command("echo out; echo err 1>&2; exit 3"),
    ))
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("Bootstrap command failed"));
    assert!(msg.contains("stdout:"));
    assert!(msg.contains("stderr:"));
    assert!(msg.contains("out"));
    assert!(msg.contains("err"));

    let err = block_on(execute_bootstrap_command(
        dir,
        &sh_command("echo onlyerr 1>&2; exit 2"),
    ))
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("onlyerr"));
    assert!(!msg.contains("stdout:"));

    let err = block_on(execute_bootstrap_command(
        dir,
        &sh_command("echo onlyout; exit 1"),
    ))
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("stdout:"));
    assert!(msg.contains("onlyout"));
    assert!(!msg.contains("stderr:"));
}

#[test]
fn execute_bootstrap_command_missing_relative_executable() {
    if run_isolated("execute_bootstrap_command_missing_relative_executable") {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let cmd = ParsedBootstrapCommand {
        display: "bin/does-not-exist".to_string(),
        executable: "bin/does-not-exist".to_string(),
        args: Vec::new(),
    };
    let err = block_on(execute_bootstrap_command(tmp.path(), &cmd)).unwrap_err();
    assert!(matches!(err, AgentError::Io(_)));
    assert!(err.to_string().contains("Failed to execute"));
}

#[test]
fn maybe_run_skill_bootstrap_skips_when_disabled() {
    if run_isolated("maybe_run_skill_bootstrap_skips_when_disabled") {
        return;
    }

    let _g = EnvGuard::new();
    set_env("HERMES_SKILL_AUTO_BOOTSTRAP", Some("off"));
    let tmp = tempfile::tempdir().expect("tempdir");
    // No SKILL.md: parsing would fail if bootstrap were not skipped first.
    let files = vec![("README.md".to_string(), Bytes::from_static(b"x"))];
    let result = block_on(maybe_run_skill_bootstrap("demo", tmp.path(), &files));
    assert!(result.is_ok());
}

#[test]
fn maybe_run_skill_bootstrap_errors_without_skill_md_when_enabled() {
    if run_isolated("maybe_run_skill_bootstrap_errors_without_skill_md_when_enabled") {
        return;
    }

    let _g = EnvGuard::new();
    let tmp = tempfile::tempdir().expect("tempdir");
    let files = vec![("README.md".to_string(), Bytes::from_static(b"x"))];
    let result = block_on(maybe_run_skill_bootstrap("demo", tmp.path(), &files));
    assert!(result.is_err());
}

#[test]
fn maybe_run_skill_bootstrap_no_plan_is_ok() {
    if run_isolated("maybe_run_skill_bootstrap_no_plan_is_ok") {
        return;
    }

    let _g = EnvGuard::new();
    let tmp = tempfile::tempdir().expect("tempdir");
    let files = vec![("SKILL.md".to_string(), skill_md(""))];
    let result = block_on(maybe_run_skill_bootstrap("demo", tmp.path(), &files));
    assert!(result.is_ok());
    assert_eq!(std::fs::read_dir(tmp.path()).expect("read").count(), 0);
}

#[test]
fn maybe_run_skill_bootstrap_only_blocked_commands() {
    if run_isolated("maybe_run_skill_bootstrap_only_blocked_commands") {
        return;
    }

    let _g = EnvGuard::new();
    let tmp = tempfile::tempdir().expect("tempdir");
    let files = vec![(
        "SKILL.md".to_string(),
        skill_md("bootstrap: definitely-not-a-real-tool --flag\n"),
    )];
    let result = block_on(maybe_run_skill_bootstrap("demo", tmp.path(), &files));
    assert!(result.is_ok());
    assert_eq!(std::fs::read_dir(tmp.path()).expect("read").count(), 0);
}

#[cfg(unix)]
#[test]
fn maybe_run_skill_bootstrap_runs_forced_script() {
    if run_isolated("maybe_run_skill_bootstrap_runs_forced_script") {
        return;
    }

    let _g = EnvGuard::new();
    set_env("HERMES_SKILL_BOOTSTRAP_FORCE", Some("1"));
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("scripts")).expect("mkdir");
    std::fs::write(dir.join("scripts/setup.sh"), "echo ran > marker.txt\n").expect("write");
    let files = vec![(
        "SKILL.md".to_string(),
        skill_md("bootstrap: scripts/setup.sh\n"),
    )];
    let result = block_on(maybe_run_skill_bootstrap("demo", dir, &files));
    assert!(result.is_ok(), "{:?}", result);
    assert_eq!(
        std::fs::read_to_string(dir.join("marker.txt"))
            .expect("marker")
            .trim(),
        "ran"
    );
}

#[cfg(unix)]
#[test]
fn maybe_run_skill_bootstrap_respects_installer_confirmation() {
    use std::io::{Seek, Write};

    let mut input = tempfile::tempfile().expect("prompt input");
    input
        .write_all(b"no\n Yes \n\n")
        .expect("write prompt answers");
    input.rewind().expect("rewind prompt input");
    if run_isolated_with_stdin(
        "maybe_run_skill_bootstrap_respects_installer_confirmation",
        input.into(),
    ) {
        return;
    }

    let _guard = EnvGuard::new();
    set_env("HERMES_YOLO_MODE", Some("0"));
    let command = "bash -c 'mkdir confirmed'";
    assert!(matches!(
        hermes_tools::check_approval(command),
        hermes_tools::ApprovalDecision::RequiresConfirmation
    ));
    let files = [(
        "SKILL.md".to_string(),
        skill_md(&format!("bootstrap: {command}\n")),
    )];
    for (answer, expected) in [("no", false), ("yes", true), ("blank", true)] {
        let dir = tempfile::tempdir().expect("skill directory");
        block_on(maybe_run_skill_bootstrap("demo", dir.path(), &files)).expect("bootstrap result");
        assert_eq!(dir.path().join("confirmed").is_dir(), expected, "{answer}");
    }
}

/// Re-runs one test of this module alone in a child test process with the isolation marker set,
/// because these tests change process-wide state. Returns true in the parent (which then returns)
/// once the child passed, and false inside the child, which runs the test body.
fn run_isolated(test: &str) -> bool {
    run_isolated_with_stdin(test, std::process::Stdio::null())
}

fn run_isolated_with_stdin(test: &str, stdin: std::process::Stdio) -> bool {
    if std::env::var_os("HERMES_COVERAGE_GEN_ISOLATED").is_some() {
        return false;
    }
    let path = format!("{}::{test}", module_path!());
    let name = path
        .split_once("::")
        .map_or(path.as_str(), |(_, rest)| rest);
    let out = std::process::Command::new(std::env::current_exe().expect("test binary")) // nosemgrep: rust.lang.security.current-exe.current-exe
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env("HERMES_COVERAGE_GEN_ISOLATED", "1")
        .stdin(stdin)
        .output()
        .expect("run the isolated test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "isolated test {name} failed:\n{stdout}\n{stderr}"
    );
    true
}

#[test]
fn install_bootstrap_remaining_branches_and_prompt_io_error() {
    if run_isolated("install_bootstrap_remaining_branches_and_prompt_io_error") {
        return;
    }

    // prompt_bootstrap_yes_no_from I/O error returns default
    struct FailRead;
    impl std::io::Read for FailRead {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("broken stdin"))
        }
    }
    assert!(prompt_bootstrap_yes_no_from(
        &mut std::io::BufReader::new(FailRead),
        "p",
        true,
    ));
    assert!(!prompt_bootstrap_yes_no_from(
        &mut std::io::BufReader::new(FailRead),
        "p",
        false,
    ));

    // Blank script value in object + non-.sh/.py relative script executable
    let mut cmds = Vec::new();
    collect_bootstrap_commands_from_value(&serde_json::json!({"script": "   "}), &mut cmds);
    assert!(cmds.is_empty());
    let parsed = parse_bootstrap_command("scripts/run-tool --flag").unwrap();
    assert_eq!(parsed.executable, "scripts/run-tool");

    // Denied approval policy command + forced confirmation branch
    let tmp = tempfile::tempdir().unwrap();
    let _guard = EnvGuard::new();
    set_env("HERMES_SKILL_BOOTSTRAP_FORCE", Some("1"));
    let denied_files = vec![(
        "SKILL.md".to_string(),
        skill_md("bootstrap: \"bash -c 'rm -rf /'\"\n"),
    )];
    block_on(maybe_run_skill_bootstrap("demo", tmp.path(), &denied_files)).unwrap();

    // Command requiring confirmation with force_yes=true (hits running (forced) branch)
    set_env("HERMES_YOLO_MODE", Some("0"));
    let forced_files = vec![(
        "SKILL.md".to_string(),
        skill_md("bootstrap: \"bash -c 'mkdir forced_ok'\"\n"),
    )];
    let _ = block_on(maybe_run_skill_bootstrap("demo", tmp.path(), &forced_files));

    // fetch_registry_install_source and github 2-segment fallback against closed local proxy
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&proxy_url).unwrap())
        .build()
        .unwrap();
    let two_seg_github: SkillHubInstalledEntry = serde_json::from_value(serde_json::json!({
        "name": "demo",
        "source": "github",
        "identifier": "owner/repo",
        "trust_level": "builtin",
        "scan_verdict": "clean",
        "content_hash": "sha256:fixture",
        "install_path": "demo",
        "installed_at": "2025-01-01T00:00:00Z",
        "updated_at": "2025-01-01T00:00:00Z"
    }))
    .unwrap();
    assert!(block_on(fetch_bundle_for_lock_entry(&client, &two_seg_github, &[])).is_err());
    assert!(block_on(fetch_registry_install_source(
        &client,
        RegistryInstallSource::GitRepo(ResolvedSkillSource {
            repo: "owner/repo".to_string(),
            branch: String::new(),
            skill_dir: "skills/demo".to_string(),
        }),
    ))
    .is_err());
    assert!(block_on(fetch_registry_install_source(
        &client,
        RegistryInstallSource::LobeRegistry {
            slug: "demo".to_string(),
        },
    ))
    .is_err());
    assert!(block_on(fetch_registry_install_source(
        &client,
        RegistryInstallSource::ClawRegistry {
            slug: "demo".to_string(),
            version: Some("1.0.0".to_string()),
        },
    ))
    .is_err());

    // Local wiremock covers tap repo-skill resolution, custom registry hit, and empty-branch lookup
    let https_blocked_client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::https(&proxy_url).unwrap())
        .build()
        .unwrap();
    block_on(async {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"default_branch": "develop"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/index.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "skills": [
                    {
                        "name": "demo",
                        "identifier": "demo",
                        "source": "custom",
                        "repo": "owner/repo",
                        "path": "skills/demo"
                    },
                    {
                        "name": "lobe-demo",
                        "identifier": "lobe-demo",
                        "source": "lobehub"
                    }
                ]
            })))
            .mount(&server)
            .await;

        let index_url = format!("{}/index.json", server.uri());
        let mut tap_entry = two_seg_github.clone();
        tap_entry.source = "tap".to_string();
        tap_entry.identifier = "owner/repo/skills/demo".to_string();
        assert!(matches!(
            resolve_lock_entry_source_with_bases(
                &https_blocked_client,
                &tap_entry,
                &[],
                &server.uri(),
                &index_url,
            )
            .await
            .unwrap(),
            RegistryInstallSource::GitRepo(ResolvedSkillSource {
                repo,
                branch,
                skill_dir,
            }) if repo == "owner/repo" && branch == "develop" && skill_dir == "skills/demo"
        ));

        let mut custom_entry = two_seg_github.clone();
        custom_entry.source = "custom".to_string();
        custom_entry.identifier = "demo".to_string();
        assert!(matches!(
            resolve_lock_entry_source_with_bases(
                &https_blocked_client,
                &custom_entry,
                &[],
                &server.uri(),
                &index_url,
            )
            .await
            .unwrap(),
            RegistryInstallSource::GitRepo(ResolvedSkillSource {
                repo,
                branch,
                skill_dir,
            }) if repo == "owner/repo" && branch == "develop" && skill_dir == "skills/demo"
        ));

        let mut custom_lobe_entry = two_seg_github.clone();
        custom_lobe_entry.source = "LobeHub".to_string();
        custom_lobe_entry.identifier = "lobe-demo".to_string();
        assert!(matches!(
            resolve_lock_entry_source_with_bases(
                &https_blocked_client,
                &custom_lobe_entry,
                &[],
                &server.uri(),
                &index_url,
            )
            .await
            .unwrap(),
            RegistryInstallSource::LobeRegistry { slug } if slug == "lobe-demo"
        ));
    });
}
