use super::*;

#[cfg(unix)]
#[test]
fn read_file_refuses_nt_reparse_and_over_limit_symlinks_before_backend_io() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).expect("outside");
    let public = outside.join("public.txt");
    touch(&public);

    for (name, target) in [
        ("mup-link", r"\Device\Mup\attacker\share\file"),
        ("global-link", r"\GLOBAL??\C:\notes.md"),
    ] {
        let link = outside.join(name);
        std::os::unix::fs::symlink(target, &link).expect("symlink");
        let (result, calls) = run_read(&[("TERMINAL_ENV", None)], link.to_str().expect("utf-8"));
        let err = result.expect_err(&format!("{name} must be refused"));
        assert!(
            err.to_string().contains("NT or device namespace"),
            "{name}: {err}"
        );
        assert_eq!(calls, 0, "{name} touched backend");
    }

    let mut next = public;
    for idx in (0..65).rev() {
        let link = outside.join(format!("hop-{idx}"));
        std::os::unix::fs::symlink(&next, &link).expect("chain symlink");
        next = link;
    }
    let (result, calls) = run_read(&[("TERMINAL_ENV", None)], next.to_str().expect("utf-8"));
    let err = result.expect_err("over-limit symlink chain must be refused");
    assert!(
        err.to_string().contains("symlink resolution limit"),
        "{err}"
    );
    assert_eq!(calls, 0);
}

#[cfg(unix)]
#[test]
fn read_file_refuses_over_limit_dotdot_symlinks_via_tilde_and_terminal_cwd() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("cwd");
    for base in [&home, &cwd] {
        std::fs::create_dir_all(base.join("real")).expect("real dir");
        touch(&base.join("public.txt"));
    }

    let make_chain = |base: &Path, prefix: &str| {
        let mut next = base.join("real");
        for idx in 1..=65 {
            let link = base.join(format!("{prefix}{idx}"));
            std::os::unix::fs::symlink(&next, &link).expect("chain symlink");
            next = link;
        }
    };
    make_chain(&home, "dir");
    make_chain(&cwd, "rel");

    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("TERMINAL_CWD", Some(cwd.as_path())),
    ];
    for candidate in ["~/dir65/../public.txt", "rel65/../public.txt"] {
        let (result, calls) = run_read(&env, candidate);
        let err = result.expect_err(&format!("{candidate} must be refused"));
        assert!(
            err.to_string().contains("symlink resolution limit"),
            "{candidate}: {err}"
        );
        assert_eq!(calls, 0, "{candidate} touched backend");
    }
}

#[cfg(unix)]
fn setup_local_parity_tree(tmp: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let home = tmp.join("home");
    let hermes_home = home.join(".hermes-agent-ultra");
    let cwd = tmp.join("cwd");
    let outside = tmp.join("outside");
    for dir in [
        home.join("dir/sub"),
        home.join("sub"),
        home.join("real"),
        cwd.clone(),
        outside.join("nested"),
    ] {
        std::fs::create_dir_all(&dir).expect("mkdir");
    }
    std::fs::write(home.join("public.txt"), "home-public-ok\n").expect("home public");
    std::fs::write(outside.join("public.txt"), "outside-public-ok\n").expect("outside public");
    std::fs::create_dir_all(&hermes_home).expect("hermes_home");
    std::fs::write(hermes_home.join("auth.json"), "SECRET-AUTH-TOKEN").expect("auth");
    std::fs::write(outside.join(".env"), "SECRET-ENV-VALUE").expect("env");

    std::os::unix::fs::symlink(outside.join("nested"), home.join("link_dir")).expect("link_dir");
    std::os::unix::fs::symlink(outside.join("nested"), cwd.join("rel_link")).expect("rel_link");
    std::os::unix::fs::symlink(home.join("sub"), home.join("link_to_sub")).expect("link_to_sub");

    let mut hop = home.join("real");
    for idx in 1..=65 {
        let link = home.join(format!("dir{idx}"));
        std::os::unix::fs::symlink(&hop, &link).expect("chain symlink");
        hop = link;
    }
    (home, hermes_home, cwd)
}

#[cfg(unix)]
#[test]
fn local_backend_read_file_parity_allows_resolved_public_and_denies_escaped_credentials() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (home, hermes_home, cwd) = setup_local_parity_tree(tmp.path());
    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
        ("TERMINAL_CWD", Some(cwd.as_path())),
    ];

    assert_eq!(
        run_local_backend_read(&env, "~/dir/sub/../../public.txt").expect("dotdot public"),
        "home-public-ok\n"
    );
    assert_eq!(
        run_local_backend_read(&env, "~/link_dir/../public.txt").expect("symlink-parent public"),
        "outside-public-ok\n"
    );
    assert_eq!(
        run_local_backend_read(&env, "rel_link/../public.txt").expect("cwd symlink-parent public"),
        "outside-public-ok\n"
    );

    let auth_err = run_local_backend_read(&env, "~/link_to_sub/../.hermes-agent-ultra/auth.json")
        .expect_err("escaped auth.json must be refused");
    assert!(auth_err.to_string().contains("Access denied"), "{auth_err}");
    assert!(!auth_err.to_string().contains("SECRET-AUTH-TOKEN"));

    let env_err =
        run_local_backend_read(&env, "rel_link/../.env").expect_err("escaped .env must be refused");
    assert!(env_err.to_string().contains("Access denied"), "{env_err}");
    assert!(!env_err.to_string().contains("SECRET-ENV-VALUE"));

    let hop_err = run_local_backend_read(&env, "~/dir65/../public.txt")
        .expect_err("over-64-hop path must be refused");
    assert!(
        hop_err.to_string().contains("symlink resolution limit"),
        "{hop_err}"
    );
}

#[cfg(unix)]
fn assert_unreadable_profile_files(
    env: &[(&str, Option<&Path>)],
    profiles: &Path,
    linked_profile: &Path,
    unrelated: &Path,
) {
    for candidate in [
        profiles.join("sym-sibling/../linked-profile/auth.json"),
        profiles.join("sym-sibling/../linked-profile/vault/secret.txt"),
        profiles.join("sym-sibling/../linked-profile/notes.txt"),
        linked_profile.join("auth.json"),
        linked_profile.join("vault/secret.txt"),
        linked_profile.join("vault"),
        linked_profile.join("notes.txt"),
        profiles.join("sym-sibling/../unrelated/notes.txt"),
        unrelated.join("notes.txt"),
    ] {
        let err = run_local_backend_read(env, candidate.to_str().expect("utf-8"))
            .expect_err(&format!("{} must fail closed", candidate.display()));
        let msg = err.to_string();
        assert!(msg.contains("Access denied"), "{msg}");
    }
}

#[cfg(unix)]
fn assert_clean_profile_listing(source: &str, text: &str) {
    assert!(text.contains("notes.txt"), "{source}:\n{text}");
    for blocked_entry in ["auth.json", "mcp_auth.json", "hub_token", "vault"] {
        assert!(
            !text.contains(blocked_entry),
            "{source} leaked {blocked_entry}:\n{text}"
        );
    }
}

#[cfg(unix)]
fn assert_unreadable_profile_listings(
    env: &[(&str, Option<&Path>)],
    profiles: &Path,
    linked_profile: &Path,
) {
    for refused_dir in [
        profiles.join("sym-sibling/."),
        profiles.join("sym-sibling/sub/.."),
        profiles.join("sym-sibling/../linked-profile"),
        linked_profile.to_path_buf(),
        profiles.join("sibling/."),
        profiles.join("sym-sibling/../unrelated"),
        profiles.join("sym-sibling/vault/."),
        linked_profile.join("vault"),
    ] {
        let dir_str = refused_dir.to_str().expect("utf-8");
        crate::test_env::with_env(env, || {
            assert!(local_directory_listing(dir_str).is_err(), "{dir_str}");
        });
        assert!(run_local_backend_read(env, dir_str).is_err(), "{dir_str}");
    }
}

#[cfg(unix)]
fn assert_readable_profile_listings(
    env: &[(&str, Option<&Path>)],
    profiles: &Path,
    linked_profile: &Path,
) {
    for listing_dir in [
        profiles.join("sym-sibling/."),
        linked_profile.to_path_buf(),
        profiles.join("sibling/."),
    ] {
        let dir_str = listing_dir.to_str().expect("utf-8");
        crate::test_env::with_env(env, || {
            let listing = local_directory_listing(dir_str)
                .expect("listing check ok")
                .expect("directory listing");
            assert_clean_profile_listing(dir_str, &listing);
        });
    }
    let unrelated = profiles.join("sym-sibling/../unrelated");
    let unrelated_listing =
        run_local_backend_read(env, unrelated.to_str().expect("utf-8")).expect("unrelated");
    assert!(
        unrelated_listing.contains("notes.txt"),
        "{unrelated_listing}"
    );
}

#[cfg(unix)]
fn setup_unreadable_profiles_tree(tmp: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let home = tmp.join("home");
    let hermes_home = home.join(".hermes-agent-ultra");
    let profiles = hermes_home.join("profiles");
    let active = profiles.join("active");
    let sibling = profiles.join("sibling");
    let linked_profile = tmp.join("outside").join("linked-profile");
    let unrelated = tmp.join("outside").join("unrelated");
    for dir in [
        active.clone(),
        sibling.join("sub"),
        sibling.join("vault"),
        linked_profile.join("sub"),
        linked_profile.join("vault"),
        unrelated.clone(),
    ] {
        std::fs::create_dir_all(&dir).expect("mkdir");
    }
    for base in [&sibling, &linked_profile] {
        std::fs::write(base.join("auth.json"), "SECRET-AUTH").expect("auth");
        std::fs::write(base.join("mcp_auth.json"), "SECRET-MCP").expect("mcp_auth");
        std::fs::write(base.join("hub_token"), "SECRET-HUB").expect("hub_token");
        std::fs::write(base.join("vault/secret.txt"), "SECRET-VAULT").expect("vault secret");
        std::fs::write(base.join("notes.txt"), "profile-notes-ok\n").expect("notes");
    }
    std::fs::write(unrelated.join("notes.txt"), "unrelated-notes-ok\n").expect("unrelated notes");
    std::os::unix::fs::symlink(&linked_profile, profiles.join("sym-sibling")).expect("sym-sibling");
    (home, profiles, active, linked_profile, unrelated)
}

#[cfg(unix)]
#[test]
fn unreadable_profiles_block_dotdot_symlink_escapes_and_dot_listings_on_local_backend() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreDirMode(PathBuf);
    impl Drop for RestoreDirMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let (home, profiles, active, linked_profile, unrelated) =
        setup_unreadable_profiles_tree(tmp.path());
    std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o111))
        .expect("chmod 0111");
    let _restore = RestoreDirMode(profiles.clone());
    if std::fs::read_dir(&profiles).is_ok() {
        return;
    }

    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(active.as_path())),
    ];
    assert_unreadable_profile_files(&env, &profiles, &linked_profile, &unrelated);
    assert_unreadable_profile_listings(&env, &profiles, &linked_profile);
    drop(_restore);
    assert_readable_profile_listings(&env, &profiles, &linked_profile);
}
