use super::*;

#[test]
fn test_protected_env_files() {
    assert!(is_protected_file(Path::new(".env")));
    assert!(is_protected_file(Path::new("/home/user/project/.env")));
    assert!(is_protected_file(Path::new(".env.local")));
    assert!(is_protected_file(Path::new(".env.production")));
}

#[test]
fn test_protected_key_files() {
    assert!(is_protected_file(Path::new("id_rsa")));
    assert!(is_protected_file(Path::new("/home/user/.ssh/id_rsa")));
    assert!(is_protected_file(Path::new("server.key")));
    assert!(is_protected_file(Path::new("cert.pem")));
    assert!(is_protected_file(Path::new("keystore.p12")));
    assert!(is_protected_file(Path::new("keystore.jks")));
}

#[test]
fn test_protected_directory() {
    assert!(is_protected_file(Path::new("/home/user/.ssh/config")));
    assert!(is_protected_file(Path::new(
        "/home/user/.gnupg/pubring.gpg"
    )));
    assert!(is_protected_file(Path::new("/home/user/.aws/credentials")));
}

#[test]
fn test_protected_name_patterns() {
    assert!(is_protected_file(Path::new("credentials.json")));
    assert!(is_protected_file(Path::new("secrets.yaml")));
    assert!(is_protected_file(Path::new("service-account.json")));
    assert!(is_protected_file(Path::new("my_credentials")));
    assert!(is_protected_file(Path::new("app_secrets")));
}

#[test]
fn test_not_protected() {
    assert!(!is_protected_file(Path::new("main.rs")));
    assert!(!is_protected_file(Path::new("Cargo.toml")));
    assert!(!is_protected_file(Path::new("README.md")));
    assert!(!is_protected_file(Path::new("src/app.rs")));
    assert!(!is_protected_file(Path::new("config.yaml")));
}

#[test]
fn test_check_read_access_blocked() {
    let guard = CredentialGuard::new();
    assert!(guard.check_read_access(Path::new(".env")).is_err());
    assert!(guard
        .check_read_access(Path::new("/home/.ssh/id_rsa"))
        .is_err());
}

#[test]
fn test_check_read_access_allowed() {
    let guard = CredentialGuard::new();
    assert!(guard.check_read_access(Path::new("main.rs")).is_ok());
    assert!(guard.check_read_access(Path::new("config.yaml")).is_ok());
}

#[test]
fn test_check_write_access_blocked_path() {
    let guard = CredentialGuard::new();
    assert!(guard
        .check_write_access(Path::new(".env"), "hello")
        .is_err());
    assert!(guard
        .check_write_access(Path::new("/etc/passwd"), "root:x:0:0")
        .is_err());
}

#[test]
fn test_extra_protected_names() {
    let guard = CredentialGuard::new().with_extra_protected_name("my_custom_secret");
    assert!(guard.is_protected_file(Path::new("my_custom_secret")));
    assert!(guard.is_protected_file(Path::new(".env"))); // still works
}

#[test]
fn test_case_insensitive() {
    assert!(is_protected_file(Path::new(".ENV")));
    assert!(is_protected_file(Path::new("Credentials.JSON")));
    assert!(is_protected_file(Path::new("ID_RSA")));
    assert!(is_protected_file(Path::new("Server.KEY")));
}

#[test]
fn write_deny_covers_the_import_credential_sources() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("hermes");
    // Read as tokens by claw migrate, import-agent and auth discovery.
    for rel in [
        ".claude/.credentials.json",
        ".codex/auth.json",
        ".pi/agent/auth.json",
        ".hermes/auth.json",
        ".reformed-agent/auth.json",
        ".hermes/.anthropic_oauth.json",
        ".hermes/.nous_oauth.json",
        ".qwen/oauth_creds.json",
    ] {
        assert!(
            is_write_denied_with_roots(&home.join(rel), Some(&home), Some(&hermes_home)),
            "{rel} is writable"
        );
    }
    // Other files in those folders, and the same names outside the home.
    for path in [
        home.join(".codex/config.toml"),
        home.join(".pi/agent/settings.json"),
        home.join(".reformed-agent/config.yaml"),
        home.join(".qwen/settings.json"),
        tmp.path().join("project/.codex/auth.json"),
        tmp.path().join("project/.qwen/oauth_creds.json"),
    ] {
        let display = path.display();
        assert!(
            !is_write_denied_with_roots(&path, Some(&home), Some(&hermes_home)),
            "{display} is refused"
        );
    }
    // A case-insensitive file system opens AUTH.JSON as auth.json.
    assert!(is_write_denied_with_roots(
        &home.join(".codex/AUTH.JSON"),
        Some(&home),
        Some(&hermes_home)
    ));
}

#[test]
fn write_deny_covers_the_memory_plugin_configs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    let denied = |path: &Path| is_write_denied_with_roots(path, Some(&home), Some(&hermes_home));
    // Each holds a memory provider's API key (Honcho's also OAuth tokens)
    // and the endpoint the plugin sends it and the memory traffic to.
    for path in [
        home.join(".honcho/config.json"),
        home.join(".hermes/honcho.json"),
        home.join(".hindsight/config.json"),
        hermes_home.join("honcho.json"),
        hermes_home.join("hindsight/config.json"),
        hermes_home.join("openviking.json"),
        hermes_home.join("mem0.json"),
        hermes_home.join("supermemory.json"),
        hermes_home.join("contextlattice.json"),
        // A case-insensitive file system opens these as the configs.
        home.join(".Honcho/CONFIG.json"),
        hermes_home.join("Mem0.JSON"),
        hermes_home.join("HindSight/config.json"),
        // An NTFS stream suffix opens the file itself.
        hermes_home.join("mem0.json::$DATA"),
        // The Hindsight plugin's env for its local daemon: the LLM key
        // and the base URL it is sent to.
        home.join(".hindsight/profiles/hermes.env"),
        home.join(".hindsight/profiles/work.env"),
    ] {
        assert!(denied(&path), "{} is writable", path.display());
    }
    // Their neighbours, and the same names outside both homes.
    for path in [
        home.join(".honcho/notes.json"),
        home.join(".hermes/config.yaml"),
        home.join(".hindsight/banks.json"),
        hermes_home.join("honcho.json.bak"),
        hermes_home.join("hindsight/data.json"),
        hermes_home.join("openviking.yaml"),
        hermes_home.join("memory.json"),
        // A token source is one file, not a folder.
        hermes_home.join("mem0.json/notes.txt"),
        hermes_home.join("supermemory.yaml"),
        hermes_home.join("contextlattice/notes.json"),
        tmp.path().join("project/honcho.json"),
        tmp.path().join("project/.honcho/config.json"),
        tmp.path().join("project/mem0.json"),
    ] {
        assert!(!denied(&path), "{} is refused", path.display());
    }
}

#[cfg(unix)]
#[test]
fn write_deny_follows_linked_memory_plugin_config_folders() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    let vault = tmp.path().join("vault");
    let banks = tmp.path().join("banks");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&hermes_home).unwrap();
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::create_dir_all(&banks).unwrap();
    std::os::unix::fs::symlink(&vault, home.join(".honcho")).unwrap();
    std::os::unix::fs::symlink(&banks, hermes_home.join("hindsight")).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("m0"), hermes_home.join("mem0.json")).unwrap();
    let denied = |path: &Path| is_write_denied_with_roots(path, Some(&home), Some(&hermes_home));

    assert!(denied(&vault.join("config.json")));
    assert!(denied(&banks.join("config.json")));
    assert!(denied(&tmp.path().join("m0")));
    assert!(!denied(&vault.join("notes.json")));
    assert!(!denied(&banks.join("data.json")));
    assert!(!denied(&tmp.path().join("m1")));
}

#[test]
fn unavailable_profile_inventory_keeps_path_protection_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let invalid = tmp.path().join("not-a-directory");
    std::fs::write(&invalid, "fixture").unwrap();
    let protected = ProtectedPaths::with_roots(Some(&invalid), Some(tmp.path()));
    let candidate = tmp.path().join("notes");
    assert!(protected.contains(&candidate));
    assert!(protected.removed_by(&candidate).is_some());
}

#[cfg(unix)]
#[test]
fn historical_profile_link_requires_a_local_target() {
    let tmp = tempfile::tempdir().unwrap();
    let notes = tmp.path().join("notes.txt");
    let profile = tmp.path().join(".reformed-agent");
    assert!(!is_write_denied_with_roots(
        &notes,
        Some(tmp.path()),
        Some(&profile)
    ));
    let link = tmp.path().join(".hermes-previous");
    std::os::unix::fs::symlink(r"\\reference.invalid\profile", link).unwrap();
    assert!(hermes_config::paths::protected_agent_homes(tmp.path()).is_err());
    // Without a complete list of installations, writes stay closed.
    assert!(is_write_denied_with_roots(
        &notes,
        Some(tmp.path()),
        Some(&profile)
    ));
}

#[test]
fn protected_paths_name_what_a_delete_would_remove() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    let previous_home = home.join(".hermes-previous");
    std::fs::create_dir_all(previous_home.join("auth")).unwrap();
    let sibling = home.join(".reformed-agent-work");
    std::fs::create_dir_all(sibling.join("mcp-tokens")).unwrap();
    std::fs::create_dir_all(&hermes_home).unwrap();
    let unrelated_file = home.join(".hermes-backup.tar");
    std::fs::write(&unrelated_file, "fixture").unwrap();
    let backup = home.join(".hermes-backup");
    std::fs::create_dir(&backup).unwrap();
    std::fs::write(backup.join("config.yaml"), "description: ordinary backup").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&backup, home.join(".hermes-backup-link")).unwrap();
    let protected = ProtectedPaths::with_roots(Some(&home), Some(&hermes_home));

    // A store, a folder holding one, and a file inside a store.
    assert!(protected.removed_by(&hermes_home.join("auth")).is_some());
    assert!(protected.removed_by(&hermes_home).is_some());
    assert!(protected.removed_by(&home).is_some());
    assert!(protected
        .removed_by(&hermes_home.join("auth/tokens.json"))
        .is_some());
    assert!(protected
        .removed_by(&home.join(".ssh/id_ed25519"))
        .is_some());
    assert!(protected.contains(&hermes_home.join("Mem0.json")));
    assert!(protected.contains(&home.join(".ssh/config")));
    assert!(protected.contains(&previous_home.join("Auth.json")));
    assert!(protected.contains(&sibling.join("mcp-tokens/key.json")));
    assert!(protected.removed_by(&sibling).is_some());
    assert!(protected.contains(&previous_home.join("auth/tokens.json")));
    assert!(protected.contains(&previous_home.join("Mem0.json")));
    assert!(protected.removed_by(&previous_home).is_some());
    assert!(!protected.contains(&previous_home.join("config.yaml")));
    assert_eq!(protected.removed_by(&unrelated_file), None);
    assert_eq!(protected.removed_by(&backup), None);
    assert!(!protected.contains(&home.join(".hermes-backup-link/auth.json")));
    assert!(protected.contains(&home.join(".reformed-agent/mcp-tokens/token.json")));
    // Neither, nor below a one-file source.
    assert_eq!(protected.removed_by(&tmp.path().join("project")), None);
    assert_eq!(protected.removed_by(&hermes_home.join("cache")), None);
    assert_eq!(
        protected.removed_by(&hermes_home.join("mem0.json/notes")),
        None
    );
    assert!(!protected.contains(&hermes_home.join("cache/a.png")));
}

#[cfg(unix)]
#[test]
fn protected_paths_find_a_linked_target_without_reading_the_folder() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&hermes_home).unwrap();
    std::fs::create_dir_all(workspace.join("nested")).unwrap();
    std::fs::write(workspace.join("nested/kept.json"), "{}").unwrap();
    let protected = || ProtectedPaths::with_roots(Some(&home), Some(&hermes_home));
    assert_eq!(protected().removed_by(&workspace), None);

    std::os::unix::fs::symlink(
        workspace.join("nested/kept.json"),
        hermes_home.join("honcho.json"),
    )
    .unwrap();
    let protected = protected();
    let found = protected.removed_by(&workspace).expect("the linked file");
    assert!(found.ends_with("kept.json"), "{}", found.display());
    assert!(protected.contains(&workspace.join("nested/kept.json")));
    assert!(!protected.contains(&workspace.join("nested")));
    // Decided from the paths: an unreadable folder gives the same answer.
    let nested = workspace.join("nested");
    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = protected.removed_by(&workspace);
    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(unreadable.is_some());

    // Deleting a link to a store removes the link, not the store.
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::os::unix::fs::symlink(hermes_home.join(".env"), other.join("env")).unwrap();
    std::os::unix::fs::symlink(&hermes_home, other.join("profile")).unwrap();
    assert_eq!(protected.removed_by(&other), None);
}

#[test]
fn write_deny_covers_every_profile_home_beside_the_active_one() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let root = tmp.path().join("root");
    let work = root.join("profiles/work");
    let play = root.join("profiles/play");
    // Not a name `--profile` can select.
    let backup = root.join("profiles/Work.bak");
    for dir in [&home, &work, &play, &backup] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(root.join("profiles/default.yaml"), "").unwrap();

    for active in [&root, &work] {
        let denied = |path: &Path| is_write_denied_with_roots(path, Some(&home), Some(active));
        assert!(!denied(&backup.join(".env")));
        for profile in [&root, &work, &play] {
            for store in [
                ".env",
                "auth.json",
                "auth/tokens.json",
                "mem0.json",
                "honcho.json",
            ] {
                let path = profile.join(store);
                let (p_disp, a_disp) = (path.display(), active.display());
                assert!(denied(&path), "{p_disp} writable from {a_disp}");
            }
            assert!(!denied(&profile.join("notes.txt")));
        }
        assert!(!denied(&root.join("profiles/default.yaml")));

        let protected = ProtectedPaths::with_roots(Some(&home), Some(active));
        assert!(protected.removed_by(&root.join("profiles")).is_some());
        assert!(protected.contains(&play.join(".env")));
        assert_eq!(protected.removed_by(&play.join("cache")), None);
    }
}

#[cfg(unix)]
#[test]
fn write_deny_covers_profiles_it_cannot_list() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let root = tmp.path().join("root");
    let profiles = root.join("profiles");
    let work = profiles.join("work");
    for dir in [&home, &work] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // Searchable but not readable: `--profile work` still finds the
    // folder, but it cannot be listed.
    let set_mode =
        |mode| std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o100);
    let listed = std::fs::read_dir(&profiles).is_ok();
    let denied = is_write_denied_with_roots(&work.join(".env"), Some(&home), Some(&root));
    let removed = ProtectedPaths::with_roots(Some(&home), Some(&root)).removed_by(&work);
    set_mode(0o700);

    // Root can list any folder, so the case cannot arise.
    assert!(
        listed || (denied && removed.is_some()),
        "an unlisted profile's .env is writable"
    );
}

#[test]
fn write_deny_refuses_an_import_credential_source_but_not_what_is_below_it() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("hermes");
    // Not a token file: a folder that happens to have the name.
    std::fs::create_dir_all(home.join(".codex/auth.json")).unwrap();

    assert!(is_write_denied_with_roots(
        &home.join(".codex/auth.json"),
        Some(&home),
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        &home.join(".codex/auth.json/notes.txt"),
        Some(&home),
        Some(&hermes_home)
    ));
}

#[cfg(unix)]
#[test]
fn write_deny_follows_an_import_credential_source_linked_to_a_missing_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let elsewhere = tmp.path().join("elsewhere");
    std::fs::create_dir_all(home.join(".qwen")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(elsewhere.join("creds"), home.join(".qwen/oauth_creds.json"))
        .unwrap();
    let hermes_home = tmp.path().join("hermes");

    assert!(is_write_denied_with_roots(
        &elsewhere.join("creds"),
        Some(&home),
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        &elsewhere.join("notes.txt"),
        Some(&home),
        Some(&hermes_home)
    ));
}

#[cfg(unix)]
#[test]
fn write_deny_follows_a_linked_import_credential_folder() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&vault).unwrap();
    std::os::unix::fs::symlink(&vault, home.join(".codex")).unwrap();
    let hermes_home = tmp.path().join("hermes");

    assert!(is_write_denied_with_roots(
        &vault.join("auth.json"),
        Some(&home),
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        &vault.join("config.toml"),
        Some(&home),
        Some(&hermes_home)
    ));
}

#[test]
fn write_deny_covers_the_global_git_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(home.join(".config/git")).expect("git config folder");
    std::fs::create_dir_all(&hermes_home).expect("profile");
    let denied = |path: &Path| is_write_denied_with_roots(path, Some(&home), Some(&hermes_home));

    // Each steers every clone (url.*.insteadOf) and can run a command (core.sshCommand).
    for rel in [".gitconfig", ".config/git/config"] {
        assert!(denied(&home.join(rel)), "{rel} is writable");
    }
    // A case-insensitive file system opens these as the same files.
    assert!(denied(&home.join(".GitConfig")));
    assert!(denied(&home.join(".config/Git/CONFIG")));
    // Git's other files there, and a repository's own config, stay writable.
    for path in [
        home.join(".config/git/ignore"),
        home.join(".gitconfig.local"),
        tmp.path().join("project/.gitconfig"),
    ] {
        assert!(!denied(&path), "{} is refused", path.display());
    }

    let protected = ProtectedPaths::with_roots(Some(&home), Some(&hermes_home));
    assert!(protected.contains(&home.join(".gitconfig")));
    assert!(protected.contains(&home.join(".config/git/config")));
    assert!(protected.removed_by(&home.join(".config/git")).is_some());
    assert_eq!(protected.removed_by(&home.join(".config/git/ignore")), None);
}

#[test]
fn write_deny_folds_dots_and_separators_before_judging_the_global_git_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(home.join(".config/git")).expect("git config folder");
    std::fs::create_dir_all(&hermes_home).expect("profile");
    let denied = |path: &Path| is_write_denied_with_roots(path, Some(&home), Some(&hermes_home));

    for path in [
        home.join("missing/../.gitconfig"),
        home.join(".config/git/../git/./config"),
        tmp.path().join("profile/../home/.gitconfig"),
        PathBuf::from(format!("{}/.gitconfig/", home.display())),
        PathBuf::from(format!("{}//.config//git//config", home.display())),
        PathBuf::from("~/.config/../.gitconfig"),
    ] {
        assert!(denied(&path), "{} is writable", path.display());
    }
}

#[cfg(unix)]
#[test]
fn write_deny_follows_links_to_and_from_the_global_git_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    let dotfiles = tmp.path().join("dotfiles");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&hermes_home).expect("profile");
    std::fs::create_dir_all(&dotfiles).expect("dotfiles");
    std::fs::write(dotfiles.join("gitconfig"), "[user]\n").expect("config");
    // A dotfiles checkout: the home's file links to the one Git really reads.
    std::os::unix::fs::symlink(dotfiles.join("gitconfig"), home.join(".gitconfig")).expect("link");
    std::os::unix::fs::symlink(home.join(".gitconfig"), tmp.path().join("notes.txt"))
        .expect("link");
    let denied = |path: &Path| is_write_denied_with_roots(path, Some(&home), Some(&hermes_home));

    assert!(denied(&dotfiles.join("gitconfig")));
    assert!(denied(&tmp.path().join("notes.txt")));
    assert!(!denied(&dotfiles.join("vimrc")));
    // A second name for the same file is refused too.
    std::fs::hard_link(dotfiles.join("gitconfig"), tmp.path().join("hard.txt")).expect("hard link");
    assert!(denied(&tmp.path().join("hard.txt")));
}

include!("tests/protected_paths.rs");

include!("tests/file_identity.rs");

include!("tests/resolved_paths.rs");

include!("tests/home_and_terminal.rs");
