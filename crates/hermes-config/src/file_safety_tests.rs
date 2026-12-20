//! One test for each class of path upstream's `get_read_block_error` refuses.

use super::*;

#[path = "file_safety_profile_budget_tests.rs"]
mod profile_budget_tests;
#[path = "file_safety_profile_perm_tests.rs"]
mod profile_perm_tests;
#[path = "file_safety_profile_tests.rs"]
mod profile_tests;
#[path = "file_safety_unc_symlink_tests.rs"]
mod unc_symlink_tests;
#[path = "file_safety_unc_tests.rs"]
mod unc_tests;

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    outside: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    // A symlink in the temp root (such as /var on macOS) consumes a test hop.
    #[cfg(unix)]
    let root = dir.path().canonicalize().expect("resolve temp root");
    #[cfg(not(unix))]
    let root = dir.path();
    let home = root.join("home");
    let outside = root.join("project");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&outside).expect("project");
    Fixture {
        _dir: dir,
        home,
        outside,
    }
}

fn touch(path: &Path) -> &Path {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("parents");
    std::fs::write(path, "fixture").expect("write");
    path
}

const FOLD_CASE: bool = cfg!(any(windows, target_os = "macos"));

fn check(fx: &Fixture, path: &Path, fold_case: bool) -> Option<String> {
    read_block_error_in(path, &fx.home, cfg!(windows), fold_case)
}

fn blocked(fx: &Fixture, path: &Path) -> String {
    check(fx, path, FOLD_CASE).unwrap_or_else(|| panic!("{} must be refused", path.display()))
}

fn allowed(fx: &Fixture, path: &Path) {
    let error = check(fx, path, FOLD_CASE);
    assert_eq!(error, None, "{} must stay readable", path.display());
}

fn check_in(home: &Path, path: &Path) -> Option<String> {
    read_block_error_in(path, home, cfg!(windows), FOLD_CASE)
}

#[cfg(unix)]
#[test]
fn refuses_device_and_process_files() {
    let fx = fixture();
    let paths = [
        "/dev/zero",
        "/dev/./urandom",
        "/dev/stdin",
        "/dev/fd/0",
        "/proc/1/environ",
        "/proc/1/task/1/mem",
        "/proc/self/cmdline",
    ];
    for raw in paths {
        let error = blocked(&fx, Path::new(raw));
        assert!(error.contains("device or process file"), "{raw}: {error}");
    }
    allowed(&fx, Path::new("/dev/null"));
}

#[test]
fn refuses_the_skills_hub_cache() {
    let fx = fixture();
    let cache = touch(&fx.home.join("skills").join(".hub").join("index.json")).to_path_buf();
    assert!(blocked(&fx, &cache).contains("skills hub cache"));
    allowed(
        &fx,
        touch(&fx.home.join("skills").join("mine").join("SKILL.md")),
    );
}

#[test]
fn refuses_each_credential_file_in_the_home_only() {
    let fx = fixture();
    for name in CREDENTIAL_FILES {
        let path = touch(&home_path(&fx.home, name)).to_path_buf();
        assert!(blocked(&fx, &path).contains("credential store"), "{name}");
        if !name.starts_with(".env") {
            allowed(&fx, touch(&home_path(&fx.outside, name)));
        }
    }
}

#[test]
fn refuses_each_credential_tree_and_its_files() {
    let fx = fixture();
    for name in CREDENTIAL_DIRS {
        let dir = home_path(&fx.home, name);
        let file = touch(&dir.join("tokens.json")).to_path_buf();
        assert!(blocked(&fx, &dir).contains("credential store"), "{name}");
        assert!(blocked(&fx, &file).contains("credential store"), "{name}");
    }
    allowed(&fx, touch(&fx.home.join("vault-notes.md")));
}

#[test]
fn refuses_project_env_files_anywhere_in_any_case() {
    let fx = fixture();
    let names = PROJECT_ENV_NAMES
        .iter()
        .copied()
        .chain([".ENV", ".env.ſtaging"]);
    for name in names {
        let path = fx.outside.join(name);
        assert!(blocked(&fx, &path).contains("environment file"), "{name}");
    }
    allowed(&fx, touch(&fx.outside.join(".env.example")));
}

#[test]
fn credential_names_match_without_case_only_where_the_file_system_ignores_it() {
    let fx = fixture();
    let path = fx.home.join("MCP-Tokens").join("server.json");
    let error = check(&fx, &path, true).expect("folded names match");
    assert!(error.contains("credential store"), "{error}");
    assert_eq!(check(&fx, &path, false), None);

    let parent_dot = fx.home.join("missing").join("..").join("auth.json");
    assert!(blocked(&fx, &parent_dot).contains("credential store"));
}

#[cfg(unix)]
#[test]
fn refuses_a_credential_store_reached_through_a_link() {
    let fx = fixture();
    touch(&fx.home.join("auth.json"));
    let link = fx.outside.join("home-link");
    std::os::unix::fs::symlink(&fx.home, &link).expect("symlink");
    assert!(blocked(&fx, &link.join("auth.json")).contains("credential store"));
    assert!(
        blocked(&fx, &link.join("mcp-tokens").join("missing.json")).contains("credential store")
    );
}

#[test]
fn a_missing_relative_path_is_allowed_through_the_default_home() {
    let relative = Path::new("notes-that-do-not-exist.md");
    assert_eq!(read_block_error(relative), None);
}

#[test]
fn a_different_active_profile_keeps_the_documented_sibling_store_private() {
    let fx = fixture();
    let sibling = fx.home.join(".reformed-agent-work");
    std::fs::create_dir_all(sibling.join("mcp-tokens")).unwrap();
    let guard = ReadSafetyGuard::for_installations(
        &fx.outside,
        crate::paths::protected_agent_homes(&fx.home),
        cfg!(windows),
        FOLD_CASE,
        &mut DefaultInstallFs,
    );
    assert!(guard
        .read_block_error(&sibling.join("mcp-tokens/fixture.json"))
        .is_some());
    assert!(guard.read_block_error(&sibling.join("notes.txt")).is_none());
}

#[test]
fn an_earlier_installation_is_found_by_a_store_nested_in_a_folder() {
    let fx = fixture();
    let nested = fx.home.join(".hermes-previous");
    touch(&nested.join("Hindsight").join("config.json"));
    // The folder name alone, a file named like a profile and an empty folder are not installations.
    std::fs::create_dir_all(fx.home.join(".hermes-scratch").join("hindsight")).unwrap();
    touch(&fx.home.join(".hermes-file"));
    std::fs::create_dir(fx.home.join(".reformed-agent-empty")).unwrap();
    assert_eq!(
        crate::paths::protected_agent_homes(&fx.home).unwrap(),
        [fx.home.join(".reformed-agent"), nested]
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = fx.home.join(".hermes-locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // A superuser can still list it; the refusal is only observable without that.
        if std::fs::read_dir(&locked).is_err() {
            assert!(crate::paths::protected_agent_homes(&fx.home).is_err());
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn an_unlisted_set_of_earlier_installations_refuses_reads() {
    let fx = fixture();
    let guard = ReadSafetyGuard::for_installations(
        &fx.home,
        Err(std::io::Error::other("fixture listing failure")),
        cfg!(windows),
        FOLD_CASE,
        &mut DefaultInstallFs,
    );
    assert_eq!(
        guard.read_block_error(touch(&fx.outside.join("notes.txt"))),
        Some("Cannot enumerate protected profiles: fixture listing failure".to_string())
    );
}

#[test]
fn refuses_this_forks_own_credential_stores() {
    let fx = fixture();
    for name in [
        "mcp_auth.json",
        "hub_token",
        "pairing.json",
        "honcho.json",
        "mem0.json",
        "supermemory.json",
        "openviking.json",
        "weixin/accounts/fixture.json",
    ] {
        let path = touch(&home_path(&fx.home, name)).to_path_buf();
        assert!(blocked(&fx, &path).contains("credential store"), "{name}");
    }
}

#[cfg(unix)]
#[test]
fn refuses_a_store_whose_folder_in_the_home_links_elsewhere() {
    let fx = fixture();
    for (name, file) in [("mcp-tokens", "server.json"), ("skills", ".hub/index.json")] {
        let target = fx.outside.join(format!("{name}-target"));
        touch(&target.join(file));
        std::os::unix::fs::symlink(&target, fx.home.join(name)).expect("symlink");
        let error = blocked(&fx, &fx.home.join(name).join(file));
        assert!(error.contains("Access denied"), "{name}: {error}");
    }
}

#[test]
fn normalize_path_lexical_handles_dots_and_empty_paths() {
    assert_eq!(
        normalize_path_lexical(Path::new("a/./b/../c")),
        PathBuf::from("a/c")
    );
    assert_eq!(normalize_path_lexical(Path::new("")), PathBuf::from("."));
    assert_eq!(normalize_path_lexical(Path::new("./.")), PathBuf::from("."));
    assert_eq!(
        normalize_path_lexical(Path::new("/x/../..")),
        PathBuf::from("/")
    );
}

#[test]
fn deny_key_strips_windows_long_drive_prefix_and_folds_case_when_requested() {
    assert_eq!(
        deny_key(Path::new(r"\\?\C:\Users\Me\Auth.json"), true, true),
        r"c:\users\me\auth.json"
    );
    assert_eq!(
        deny_key(Path::new("C:/Users/Me/Auth.json"), true, true),
        r"c:\users\me\auth.json"
    );
    assert_eq!(
        deny_key(Path::new("//?/C:/Users/Me/Auth.json"), true, true),
        r"c:\users\me\auth.json"
    );
    assert_eq!(deny_key(Path::new(r"\\?\C:"), true, true), r"\\?\c:");
    assert_eq!(
        deny_key(
            Path::new(r"\\?\UNC\localhost\C$\Users\Me\Auth.json"),
            true,
            true
        ),
        r"c:\users\me\auth.json"
    );
    assert_eq!(
        deny_key(
            Path::new(r"\\?\unc\127.0.0.1\c$\Users\Me\Auth.json"),
            true,
            true
        ),
        r"c:\users\me\auth.json"
    );
    assert_eq!(
        deny_key(
            Path::new(r"\\?\UNC\[::1]\C$\Users\Me\Auth.json"),
            true,
            true
        ),
        r"c:\users\me\auth.json"
    );
    assert_eq!(
        deny_key(Path::new(r"\\?\UNC\fileserver\share\Auth.json"), true, true),
        r"\\fileserver\share\auth.json"
    );
    assert_eq!(
        deny_key(Path::new("/tmp/Auth.json"), false, false),
        "/tmp/Auth.json"
    );
}

#[test]
fn project_env_names_fold_as_python_casefold() {
    let fx = fixture();
    for name in [".env.teﬆ", ".ENV.ﬆaging"] {
        let error = blocked(&fx, &fx.outside.join(name));
        assert!(error.contains("environment file"), "{name}: {error}");
    }
}

#[test]
fn a_directory_with_a_project_env_name_is_allowed() {
    let fx = fixture();
    let venv = fx.outside.join(".env");
    std::fs::create_dir_all(&venv).expect("venv");
    allowed(&fx, &venv);
}

#[cfg(unix)]
#[test]
fn refuses_dangling_protected_symlinks_and_intermediate_device_hops() {
    let fx = fixture();
    let missing_token_link = fx.outside.join("missing-token");
    std::os::unix::fs::symlink(
        fx.home.join("mcp-tokens").join("missing.json"),
        &missing_token_link,
    )
    .expect("dangling store link");
    assert!(blocked(&fx, &missing_token_link).contains("credential store"));

    let dangling_dir_link = fx.outside.join("missing-tokens-dir");
    std::os::unix::fs::symlink(fx.home.join("mcp-tokens"), &dangling_dir_link)
        .expect("dangling dir link");
    assert!(blocked(&fx, &dangling_dir_link.join("missing.json")).contains("credential store"));

    let rel_dot_link = fx.outside.join("rel-dot-auth");
    std::os::unix::fs::symlink("./../home/auth.json", &rel_dot_link).expect("rel dot link");
    assert!(blocked(&fx, &rel_dot_link).contains("credential store"));

    let stdin_link = fx.outside.join("stdin-link");
    std::os::unix::fs::symlink("/dev/stdin", &stdin_link).expect("stdin link");
    let hop_stdin = fx.outside.join("hop-stdin");
    std::os::unix::fs::symlink(&stdin_link, &hop_stdin).expect("hop stdin link");
    for candidate in [&stdin_link, &hop_stdin] {
        assert!(
            blocked(&fx, candidate).contains("device or process file"),
            "{}",
            candidate.display()
        );
    }

    let proc_link = fx.outside.join("proc-environ");
    std::os::unix::fs::symlink("/proc/self/environ", &proc_link).expect("proc link");
    assert!(blocked(&fx, &proc_link).contains("device or process file"));
}

#[cfg(unix)]
#[test]
fn symlink_loops_and_parent_escapes_from_protected_links_terminate_cleanly() {
    let fx = fixture();
    let loop_a = fx.outside.join("loop-a");
    let loop_b = fx.outside.join("loop-b");
    std::os::unix::fs::symlink(&loop_b, &loop_a).expect("loop a");
    std::os::unix::fs::symlink(&loop_a, &loop_b).expect("loop b");
    allowed(&fx, &loop_a);
    let loop_home = loop_a.join("..").join("hermes");
    assert!(!resolve_for(&loop_home, false).as_os_str().is_empty());
    let loop_guard = ReadSafetyGuard::for_home(&loop_home, false, false);
    assert!(loop_guard
        .read_block_error(&loop_home.join("auth.json"))
        .is_some());

    std::fs::create_dir_all(fx.home.join("vault")).expect("vault");
    touch(&fx.home.join("vault-notes.md"));
    let vault_link = fx.outside.join("vault-link");
    std::os::unix::fs::symlink(fx.home.join("vault"), &vault_link).expect("vault link");
    allowed(&fx, &vault_link.join("..").join("vault-notes.md"));
    allowed(&fx, &vault_link.join(".").join("..").join("vault-notes.md"));
    assert!(blocked(&fx, &vault_link.join("secret.txt")).contains("credential store"));
}

#[cfg(unix)]
#[test]
fn refuses_symlink_chains_at_and_beyond_64_hops_without_canonicalize() {
    let fx = fixture();
    let canonical_outside = std::fs::canonicalize(&fx.outside).expect("canonical outside");
    let public = touch(&fx.outside.join("public.txt")).to_path_buf();
    let auth = touch(&fx.home.join("auth.json")).to_path_buf();

    let build_chain = |prefix: &str, hops: usize, final_target: &Path| -> PathBuf {
        let mut next = final_target.to_path_buf();
        for idx in (0..hops).rev() {
            let link = fx.outside.join(format!("{prefix}-{idx}"));
            std::os::unix::fs::symlink(&next, &link).expect("chain symlink");
            next = link;
        }
        next
    };

    let within_public = build_chain("ok63", 63, &public);
    allowed(&fx, &within_public);
    let within_auth = build_chain("auth63", 63, &auth);
    assert!(blocked(&fx, &within_auth).contains("credential store"));

    let over_public = build_chain("over65", 65, &public);
    let chain = resolve_path_chain(&over_public);
    assert_eq!(chain.len(), 65);
    assert_eq!(chain.last(), Some(&canonical_outside.join("over65-64")));
    assert!(blocked(&fx, &over_public).contains("symlink resolution limit"));

    let over_mup = build_chain("mup65", 65, Path::new(r"\Device\Mup\attacker\share\file"));
    let mup_chain = resolve_path_chain(&over_mup);
    assert_eq!(
        mup_chain.last(),
        Some(&PathBuf::from(r"\Device\Mup\attacker\share\file"))
    );
    assert!(blocked(&fx, &over_mup).contains("NT or device namespace"));

    let dot_home = build_chain("dot65", 65, &fx.outside)
        .join("..")
        .join("hermes");
    assert!(!resolve_for(&dot_home, false).as_os_str().is_empty());
    let dot_guard = ReadSafetyGuard::for_home(&dot_home, false, false);
    assert!(dot_guard.read_block_error(&dot_home).is_some());
}

#[test]
fn prepared_guard_matches_resolved_directory_entries() {
    let fx = fixture();
    let canonical_home = std::fs::canonicalize(&fx.home).expect("canonical home");
    let canonical_outside = std::fs::canonicalize(&fx.outside).expect("canonical outside");
    let guard = ReadSafetyGuard::for_home(&fx.home, cfg!(windows), FOLD_CASE);
    assert!(guard.is_resolved_entry_blocked(&canonical_home.join("auth.json"), false));
    assert!(guard.is_resolved_entry_blocked(&canonical_outside.join(".env"), false));
    assert!(!guard.is_resolved_entry_blocked(&canonical_outside.join(".env"), true));
    assert!(guard.is_resolved_entry_blocked(Path::new("/dev/stdin"), false));
    assert!(guard.is_resolved_entry_blocked(Path::new(r"\\?\UNC\attacker\share\file"), false));
    assert!(!guard.is_resolved_entry_blocked(&canonical_outside.join("notes.md"), false));
    assert_eq!(
        resolve_chain_from(fx.outside.join("./auth.json"), cfg!(windows)).0,
        vec![canonical_outside.join("auth.json")]
    );
    assert_eq!(
        resolve_chain_from(
            PathBuf::from("./hermes-nonexistent-read-safety-fixture/auth.json"),
            cfg!(windows)
        )
        .0,
        vec![PathBuf::from(
            "hermes-nonexistent-read-safety-fixture/auth.json"
        )]
    );
}

/// A home folder with more entries than the probe budget is still listed: only
/// names that could be an installation are charged.
#[cfg(unix)]
#[test]
fn a_crowded_home_folder_does_not_close_every_read() {
    let fx = fixture();
    for n in 0..=MAX_GUARD_PROBES {
        std::fs::File::create(fx.home.join(format!("f{n}"))).unwrap();
    }
    let earlier = fx.home.join(".hermes-agent-ultra");
    std::fs::create_dir(&earlier).unwrap();
    std::fs::write(earlier.join("state.db"), "").unwrap();
    let homes = crate::paths::protected_agent_homes(&fx.home).unwrap();
    assert!(homes.contains(&earlier), "{homes:?}");
}
