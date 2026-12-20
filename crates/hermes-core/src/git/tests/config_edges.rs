#[test]
fn git_helper_edge_cases_cover_paths_home_and_head_parsing() {
    assert_eq!(lexical_parent(Path::new("standalone.conf")), PathBuf::new());
    assert_eq!(
        canonical_parent(Path::new("standalone.conf")),
        PathBuf::new()
    );
    assert!(gitdir_condition_matches_with_home(
        b"~/repo/",
        Path::new("config"),
        &[],
        false,
        || None,
    ));
    assert!(wildmatch_segment(b"[[:a]", b"a", false));

    assert_eq!(
        simplify_windows_verbatim(PathBuf::from("plain/path")),
        PathBuf::from("plain/path")
    );
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        assert_eq!(
            simplify_windows_verbatim(PathBuf::from(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            simplify_windows_verbatim(PathBuf::from(r"\\?\C:\repo")),
            PathBuf::from(r"C:\repo")
        );
        let non_utf8 = PathBuf::from(std::ffi::OsString::from_wide(&[0xD800]));
        assert_eq!(simplify_windows_verbatim(non_utf8.clone()), non_utf8);
    }

    let tmp = tempfile::tempdir().unwrap();
    let no_head = tmp.path().join("missing-head");
    assert!(!is_valid_head(&no_head));
    let dir_head = tmp.path().join("dir-head");
    std::fs::create_dir(&dir_head).unwrap();
    assert!(!is_valid_head(&dir_head));
    let no_nl_head = tmp.path().join("HEAD");
    std::fs::write(&no_nl_head, "ref: refs/heads/main").unwrap();
    assert!(is_valid_head(&no_nl_head));
    assert!(!is_valid_head_with(&no_nl_head, |_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected read failure",
        ))
    }));

    // Non-symlink `.git` whose follow-metadata call fails must fail closed.
    let meta_fail_repo = tmp.path().join("meta_fail_repo");
    new_repo(&meta_fail_repo);
    assert!(find_git_dirs_with(
        &meta_fail_repo,
        |p| std::fs::symlink_metadata(p),
        |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected metadata failure",
            ))
        }
    )
    .is_none());

    let base = tmp.path().join("config");
    let home = git_home_dir().expect("home dir");
    let norm_home = lexical_normalize(&home);
    assert_eq!(include_path(&base, b"~/"), Some(norm_home.clone()));
    assert_eq!(include_path(&base, b"~//sub"), Some(norm_home.join("sub")));
    assert_eq!(include_path(&base, b"~"), Some(norm_home));

    // Missing git binary hits spawn-failure paths in both workspace_git_with and list_config_file.
    let missing_git = tmp.path().join("missing-git-executable");
    assert!(
        workspace_git_with(missing_git.as_os_str(), tmp.path(), LazyFetchGuard::Flag).is_none()
    );
    let mut cache = HashMap::new();
    assert!(list_config_file(missing_git.as_os_str(), &no_nl_head, &mut cache).is_none());
}

#[test]
fn repository_config_edge_cases_cover_valueless_keys_depth_detached_and_missing_config() {
    let tmp = tempfile::tempdir().unwrap();

    // Missing `.git/config` returns Some(false).
    let no_cfg = tmp.path().join("no_cfg");
    new_repo(&no_cfg);
    std::fs::remove_file(no_cfg.join(".git/config")).unwrap();
    assert_eq!(
        repository_config_names_a_user(std::ffi::OsStr::new("git"), &no_cfg),
        Some(false)
    );

    // Valueless config key, non-path includeIf variable, and detached HEAD onbranch:.
    let edge = tmp.path().join("edge");
    new_repo(&edge);
    std::fs::write(
        edge.join("evil.conf"),
        format!("[core]\n\texcludesFile = ~{USER}/x\n"),
    )
    .unwrap();
    std::fs::write(
            edge.join(".git/config"),
            "[core]\n\tvalonly\n[includeIf \"gitdir:./\"]\n\tnote = clean\n[includeIf \"onbranch:main\"]\n\tpath = ../evil.conf\n",
        )
        .unwrap();
    std::fs::write(
        edge.join(".git/HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    )
    .unwrap();
    assert!(workspace_git(&edge, LazyFetchGuard::NoPromisorRemote).is_some());

    // Include chain exceeding MAX_INCLUDE_DEPTH fails closed.
    let deep = tmp.path().join("deep");
    new_repo(&deep);
    for i in 0..=MAX_INCLUDE_DEPTH {
        let body = if i < MAX_INCLUDE_DEPTH {
            format!("[include]\n\tpath = inc{}.conf\n", i + 1)
        } else {
            "[core]\n\tbare = false\n".to_string()
        };
        std::fs::write(deep.join(format!("inc{i}.conf")), body).unwrap();
    }
    git(&deep, &["config", "include.path", "../inc0.conf"]);
    assert_eq!(
        repository_config_names_a_user(std::ffi::OsStr::new("git"), &deep),
        None
    );
}

#[cfg(unix)]
#[test]
fn unix_git_fallback_probe_fake_listing_and_fs_error_paths() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();

    // Older git without `--no-lazy-fetch` falls back to version check (supported and unsupported).
    let old_git = tmp.path().join("old-git");
    write_script(
            &old_git,
            "#!/bin/sh\nif [ \"$1\" = \"--no-lazy-fetch\" ]; then exit 1; fi\necho 'git version 2.44.0'\n",
        );
    assert_eq!(
        probe_lazy_fetch_guard(old_git.as_os_str()),
        Some(LazyFetchGuard::NoPromisorRemote)
    );
    let too_old_git = tmp.path().join("too-old-git");
    write_script(
            &too_old_git,
            "#!/bin/sh\nif [ \"$1\" = \"--no-lazy-fetch\" ]; then exit 1; fi\necho 'git version 2.39.0'\n",
        );
    assert_eq!(probe_lazy_fetch_guard(too_old_git.as_os_str()), None);

    // Failing `git config --includes` listing returns None.
    let fail_git = tmp.path().join("fail-git");
    write_script(&fail_git, "#!/bin/sh\nexit 1\n");
    assert!(workspace_git_with(fail_git.as_os_str(), tmp.path(), LazyFetchGuard::Flag).is_none());

    // Valueless dotless key is skipped; local scope user-naming key is refused.
    let dotless_git = tmp.path().join("dotless-git");
    write_script(&dotless_git, "#!/bin/sh\nprintf 'local\\0nodot\\0'\n");
    assert!(
        workspace_git_with(dotless_git.as_os_str(), tmp.path(), LazyFetchGuard::Flag).is_some()
    );
    let user_git = tmp.path().join("user-git");
    write_script(
        &user_git,
        &format!("#!/bin/sh\nprintf 'local\\0core.excludesfile\\n~{USER}/x\\0'\n"),
    );
    assert!(workspace_git_with(user_git.as_os_str(), tmp.path(), LazyFetchGuard::Flag).is_none());

    // Regular file where a directory is expected causes ENOTDIR even as root.
    let not_a_dir = tmp.path().join("not_a_dir");
    std::fs::write(&not_a_dir, "not a directory\n").unwrap();
    assert!(find_git_dirs(&not_a_dir).is_none());

    // Valid symlink `.git` pointing to a real git directory resolves cleanly.
    let sym_target = tmp.path().join("sym_target");
    new_repo(&sym_target);
    let sym_wt = tmp.path().join("sym_wt");
    std::fs::create_dir(&sym_wt).unwrap();
    symlink(sym_target.join(".git"), sym_wt.join(".git")).unwrap();
    assert!(find_git_dirs(&sym_wt).unwrap().is_some());

    // Symlink loops on `.git/config` and on an included config file return None.
    let loop_cfg = tmp.path().join("loop_cfg");
    new_repo(&loop_cfg);
    std::fs::remove_file(loop_cfg.join(".git/config")).unwrap();
    symlink("config", loop_cfg.join(".git/config")).unwrap();
    assert_eq!(
        repository_config_names_a_user(std::ffi::OsStr::new("git"), &loop_cfg),
        None
    );

    let loop_inc = tmp.path().join("loop_inc");
    new_repo(&loop_inc);
    symlink("loop.conf", loop_inc.join("loop.conf")).unwrap();
    git(&loop_inc, &["config", "include.path", "../loop.conf"]);
    assert_eq!(
        repository_config_names_a_user(std::ffi::OsStr::new("git"), &loop_inc),
        None
    );
}

#[test]
fn child_env_covers_git_dir_directory_and_home_fallbacks() {
    if let Some(repo) = std::env::var_os("HERMES_GIT_EDGE_REPO") {
        let repo = PathBuf::from(repo);
        let dirs = find_git_dirs(&repo).unwrap().unwrap();
        assert_eq!(
            dirs.git_dir,
            canonicalize_clean(&repo.join(".git")).unwrap()
        );
        return;
    }
    #[cfg(unix)]
    if std::env::var_os("HERMES_GIT_EDGE_NO_HOME").is_some() {
        assert_eq!(git_home_dir(), std::env::home_dir());
        return;
    }
    #[cfg(windows)]
    if let Some(expected) = std::env::var_os("HERMES_GIT_EDGE_HOME") {
        let expected = if expected.is_empty() {
            std::env::home_dir()
        } else {
            Some(PathBuf::from(expected))
        };
        assert_eq!(git_home_dir(), expected);
        return;
    }
    let test_name = "git::tests::child_env_covers_git_dir_directory_and_home_fallbacks";
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    let dot_git = canonicalize_clean(&repo.join(".git")).unwrap();
    run_in_child_env(
        test_name,
        &[
            ("HERMES_GIT_EDGE_REPO", repo.as_os_str()),
            ("GIT_DIR", dot_git.as_os_str()),
        ],
    );
    #[cfg(unix)]
    run_in_child_env(
        test_name,
        &[
            ("HERMES_GIT_EDGE_NO_HOME", std::ffi::OsStr::new("1")),
            ("HOME", std::ffi::OsStr::new("")),
        ],
    );
    #[cfg(windows)]
    {
        run_in_child_env(
            test_name,
            &[
                (
                    "HERMES_GIT_EDGE_HOME",
                    std::ffi::OsStr::new(r"C:\Users\hermes"),
                ),
                ("HOME", std::ffi::OsStr::new("")),
                ("HOMEDRIVE", std::ffi::OsStr::new("C:")),
                ("HOMEPATH", std::ffi::OsStr::new(r"\Users\hermes")),
            ],
        );
        run_in_child_env(
            test_name,
            &[
                ("HERMES_GIT_EDGE_HOME", std::ffi::OsStr::new("")),
                ("HOME", std::ffi::OsStr::new("")),
                ("HOMEDRIVE", std::ffi::OsStr::new("")),
                ("HOMEPATH", std::ffi::OsStr::new("")),
            ],
        );
    }
}
