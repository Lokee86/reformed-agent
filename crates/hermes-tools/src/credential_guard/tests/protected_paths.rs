#[test]
fn write_deny_matches_upstream_sensitive_paths() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&hermes_home).expect("profile");

    for path in ["/etc/shadow", "/etc/passwd", "/etc/sudoers"] {
        assert!(is_write_denied_with_roots(
            Path::new(path),
            Some(&home),
            Some(&hermes_home)
        ));
    }
    for path in [
        "/etc/hosts",
        "/private/etc/hosts",
        "/private/etc/passwd",
        "/private/etc/shadow",
        "/private/etc/sudoers",
    ] {
        assert!(is_write_denied_with_roots(
            Path::new(path),
            Some(&home),
            Some(&hermes_home)
        ));
    }
    assert!(is_write_denied_with_roots(
        Path::new("/etc/sudoers.d/custom"),
        Some(&home),
        Some(&hermes_home)
    ));
    assert!(is_write_denied_with_roots(
        Path::new("/etc/systemd/system/evil.service"),
        Some(&home),
        Some(&hermes_home)
    ));
    for path in [
        "/private/etc/ssh/sshd_config",
        "/private/etc/sudoers.d/custom",
        "/private/var/db/something",
        "/boot/grub/grub.cfg",
    ] {
        assert!(is_write_denied_with_roots(
            Path::new(path),
            Some(&home),
            Some(&hermes_home)
        ));
    }

    for rel in [
        ".ssh/authorized_keys",
        ".ssh/id_ed25519",
        ".aws/credentials",
        ".gnupg/secring.gpg",
        ".kube/config",
        ".docker/config.json",
        ".azure/config",
        ".config/gh/hosts.yml",
        ".netrc",
        ".bashrc",
        ".zshrc",
        ".profile",
        ".bash_profile",
        ".zprofile",
        ".npmrc",
        ".pypirc",
        ".pgpass",
    ] {
        assert!(is_write_denied_with_roots(
            &home.join(rel),
            Some(&home),
            Some(&hermes_home)
        ));
    }

    assert!(is_write_denied_with_roots(
        &hermes_home.join(".env"),
        Some(&home),
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        &hermes_home.join("config.yaml"),
        Some(&home),
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        Path::new("/tmp/safe_file.txt"),
        Some(&home),
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        Path::new("/home/user/project/main.py"),
        Some(&home),
        Some(&hermes_home)
    ));
}

#[test]
fn write_deny_matches_home_files_and_folders_in_any_spelling_of_their_names() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&hermes_home).expect("profile");
    let denied = |path: &Path| is_write_denied_with_roots(path, Some(&home), Some(&hermes_home));

    // A case-insensitive file system (macOS, Windows) opens each as the protected file,
    // and NTFS opens a name with a stream suffix as the file itself.
    for rel in [
        ".BASHRC",
        ".Netrc",
        ".ZshRC",
        ".PGPASS",
        ".bashrc::$DATA",
        ".DOCKER/config.json",
        ".Azure/config",
        ".config/GH/hosts.yml",
        ".Config/gh/hosts.yml",
        ".SSH/authorized_keys",
    ] {
        assert!(denied(&home.join(rel)), "{rel} is writable");
    }
    // Names that only begin like one stay writable.
    for rel in [
        ".bashrc.bak",
        ".dockerfile",
        ".config/ghostty/config",
        "notes/.Netrc.md",
    ] {
        assert!(!denied(&home.join(rel)), "{rel} is refused");
    }
}

#[test]
fn write_deny_protects_the_credential_stores_under_the_hermes_home() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(hermes_home.join("auth")).expect("auth dir");
    let denied = |path: &Path| is_write_denied_with_roots(path, Some(&home), Some(&hermes_home));

    for rel in [
        "auth",
        "auth/tokens.json",
        "auth/pool.json",
        "auth/provenance.key",
        "auth/google_oauth.json",
        "auth/new-store.json",
        "mcp_auth.json",
        "hub_token",
        "auth.json",
        "plugin-provenance.json",
        "plugin-provenance.json.lock",
    ] {
        assert!(denied(&hermes_home.join(rel)), "{rel} was writable");
    }
    // Control files stay writable, as upstream keeps them (#45947).
    for rel in ["config.yaml", "mcp_servers.json", "authority.md"] {
        assert!(!denied(&hermes_home.join(rel)), "{rel} was denied");
    }
}

#[cfg(unix)]
#[test]
fn write_deny_follows_a_link_into_the_hermes_auth_store() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(hermes_home.join("auth")).expect("auth dir");
    let link = tmp.path().join("innocent");
    std::os::unix::fs::symlink(hermes_home.join("auth"), &link).expect("link");

    assert!(is_write_denied_with_roots(
        &link.join("tokens.json"),
        None,
        Some(&hermes_home)
    ));
    // `..` after a linked folder is taken where the link leads.
    std::fs::create_dir_all(hermes_home.join("skills")).expect("skills dir");
    let into_home = tmp.path().join("shortcut");
    std::os::unix::fs::symlink(hermes_home.join("skills"), &into_home).expect("link");
    assert!(is_write_denied_with_roots(
        &into_home.join("../auth/tokens.json"),
        None,
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        &into_home.join("../authority.md"),
        None,
        Some(&hermes_home)
    ));
}

#[test]
fn write_deny_matches_the_stores_whatever_their_case_or_stream_suffix() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(&hermes_home).expect("home");
    let denied =
        |rel: &str| is_write_denied_with_roots(&hermes_home.join(rel), None, Some(&hermes_home));

    for rel in [
        "AUTH/pool.json",
        "Auth/tokens.json",
        "MCP_AUTH.JSON",
        "Auth.Json",
        ".ENV",
        "mcp_auth.json::$DATA",
        "hub_token:alt",
        "auth.jſon",
        "mcp_auth.jſon",
    ] {
        assert!(denied(rel), "{rel} was writable");
    }
    for rel in ["AUTHORITY.md", "Config.yaml", "notes:auth"] {
        assert!(!denied(rel), "{rel} was denied");
    }
}

#[cfg(unix)]
#[test]
fn write_deny_follows_a_store_link_to_a_target_not_yet_created() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(hermes_home.join("auth")).expect("auth dir");
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(&vault).expect("vault");
    std::os::unix::fs::symlink(
        vault.join("custom.dat"),
        hermes_home.join("auth/tokens.json"),
    )
    .expect("link");

    assert!(is_write_denied_with_roots(
        &vault.join("custom.dat"),
        None,
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        &vault.join("notes.md"),
        None,
        Some(&hermes_home)
    ));
}

#[cfg(unix)]
#[test]
fn write_deny_follows_a_known_store_link_in_an_auth_folder_it_cannot_list() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().expect("tempdir");
    let hermes_home = tmp.path().join("profile");
    let auth = hermes_home.join("auth");
    std::fs::create_dir_all(&auth).expect("auth dir");
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(&vault).expect("vault");
    std::fs::write(vault.join("pool.dat"), "{}").expect("store");
    std::os::unix::fs::symlink(vault.join("pool.dat"), auth.join("pool.json")).expect("link");
    std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o111)).expect("chmod");

    let pool_denied = is_write_denied_with_roots(&vault.join("pool.dat"), None, Some(&hermes_home));
    let notes_denied =
        is_write_denied_with_roots(&vault.join("notes.md"), None, Some(&hermes_home));
    std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    assert!(pool_denied, "the pool's link target was writable");
    assert!(!notes_denied);
}

#[cfg(unix)]
#[test]
fn write_deny_follows_a_store_file_linked_out_of_the_auth_folder() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(hermes_home.join("auth")).expect("auth dir");
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(&vault).expect("vault");
    std::fs::write(vault.join("custom.dat"), "{}").expect("store");
    std::os::unix::fs::symlink(
        vault.join("custom.dat"),
        hermes_home.join("auth/tokens.json"),
    )
    .expect("link");

    assert!(is_write_denied_with_roots(
        &vault.join("custom.dat"),
        None,
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        &vault.join("notes.md"),
        None,
        Some(&hermes_home)
    ));
}

#[cfg(unix)]
#[test]
fn write_deny_follows_a_dangling_link_at_a_top_level_store() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let hermes_home = tmp.path().join("profile");
    std::fs::create_dir_all(&hermes_home).expect("home");
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(&vault).expect("vault");
    for store in [".env", "auth.json", "mcp_auth.json", "hub_token"] {
        let target = vault.join(format!("new-{store}"));
        std::os::unix::fs::symlink(&target, hermes_home.join(store)).expect("link");
        assert!(
            is_write_denied_with_roots(&target, None, Some(&hermes_home)),
            "{store}"
        );
    }
    std::os::unix::fs::symlink(vault.join("new-auth"), hermes_home.join("auth"))
        .expect("auth link");

    assert!(is_write_denied_with_roots(
        &vault.join("new-auth").join("tokens.json"),
        None,
        Some(&hermes_home)
    ));
    assert!(!is_write_denied_with_roots(
        &vault.join("notes.md"),
        None,
        Some(&hermes_home)
    ));
}
