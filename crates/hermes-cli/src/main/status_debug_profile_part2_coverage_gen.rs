#[tokio::test]
async fn profile_delete_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let m = config_err(profile(tmp.path(), "delete", ProfileArgs::default()).await);
    assert!(m.contains("Missing profile name"));
    let m = config_err(
        profile(
            tmp.path(),
            "delete",
            ProfileArgs {
                name: s("nope"),
                yes: true,
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("not found"));

    let path = write_profile(tmp.path(), "gone", "name: gone\n");
    write_profile(tmp.path(), "keep", "name: keep\n");
    write_aliases(tmp.path(), &[("a", "gone"), ("b", "keep")]);
    write_active_profile_name(&pdir(tmp.path()), "gone").unwrap();
    profile(
        tmp.path(),
        "delete",
        ProfileArgs {
            name: s("a"),
            yes: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!path.exists());
    let aliases = read_aliases(tmp.path());
    assert_eq!(aliases.len(), 1);
    assert_eq!(aliases.get("b").map(String::as_str), Some("keep"));
    assert_eq!(read_active_profile_name(&pdir(tmp.path())), None);
}

#[cfg(unix)]
#[tokio::test]
async fn profile_delete_refuses_symlinked_profiles_dir() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("work.yaml");
    std::fs::write(&victim, "name: work\n").unwrap();

    let tmp = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), pdir(tmp.path())).unwrap();
    let err = config_err(
        profile(
            tmp.path(),
            "delete",
            ProfileArgs {
                name: s("work"),
                yes: true,
                ..Default::default()
            },
        )
        .await,
    );
    assert!(err.contains("not a real directory"), "{err}");
    assert!(victim.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn profile_delete_refuses_symlinked_yaml_alongside_regular_yml() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("work.yaml");
    std::fs::write(&victim, "name: work\n").unwrap();

    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(pdir(tmp.path())).unwrap();
    let yml = pdir(tmp.path()).join("work.yml");
    std::fs::write(&yml, "name: work\n").unwrap();
    let yaml_link = pdir(tmp.path()).join("work.yaml");
    std::os::unix::fs::symlink(&victim, &yaml_link).unwrap();

    let err = config_err(
        profile(
            tmp.path(),
            "delete",
            ProfileArgs {
                name: s("work"),
                yes: true,
                ..Default::default()
            },
        )
        .await,
    );
    assert!(err.contains("non-regular"), "{err}");
    assert!(yaml_link.symlink_metadata().is_ok());
    assert!(yml.exists());
    assert!(victim.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn profile_delete_refuses_non_regular_target_and_allows_regular_yml() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_target = pdir(tmp.path()).join("folder.yaml");
    std::fs::create_dir_all(&dir_target).unwrap();
    let err = config_err(
        profile(
            tmp.path(),
            "delete",
            ProfileArgs {
                name: s("folder"),
                yes: true,
                ..Default::default()
            },
        )
        .await,
    );
    assert!(err.contains("non-regular"), "{err}");
    assert!(dir_target.is_dir());

    let only_yml = pdir(tmp.path()).join("alt.yml");
    std::fs::write(&only_yml, "name: alt\n").unwrap();
    profile(
        tmp.path(),
        "delete",
        ProfileArgs {
            name: s("alt"),
            yes: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!only_yml.exists());
}

#[tokio::test]
async fn profile_delete_rejects_invalid_name_and_aborts_without_yes() {
    let tmp = tempfile::tempdir().unwrap();
    let err = config_err(
        profile(
            tmp.path(),
            "delete",
            ProfileArgs {
                name: s("../evil"),
                yes: true,
                ..Default::default()
            },
        )
        .await,
    );
    assert!(err.contains("Invalid profile name"), "{err}");

    write_profile(tmp.path(), "stay", "name: stay\n");
    let err = config_err(
        profile(
            tmp.path(),
            "delete",
            ProfileArgs {
                name: s("ghost"),
                yes: true,
                ..Default::default()
            },
        )
        .await,
    );
    assert!(err.contains("not found"), "{err}");
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        profile(
            tmp.path(),
            "delete",
            ProfileArgs {
                name: s("stay"),
                yes: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(pdir(tmp.path()).join("stay.yaml").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn profile_delete_surfaces_io_errors_and_prompt_swap_race() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(pdir(tmp.path())).unwrap();
    let yml = pdir(tmp.path()).join("swap.yml");
    std::fs::write(&yml, "name: swap\n").unwrap();

    let err = delete_profile_file_with(&pdir(tmp.path()), "swap", "swap", |_| async {
        std::fs::write(pdir(tmp.path()).join("swap.yaml"), "name: swap\n").unwrap();
        Ok(true)
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("changed before deletion"), "{err}");

    let aborted =
        delete_profile_file_with(&pdir(tmp.path()), "swap", "swap", |_| async { Ok(false) })
            .await
            .unwrap();
    assert_eq!(aborted, None);

    // SAFETY: geteuid takes no arguments and touches no memory.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::geteuid() != 0 } {
        let dir = pdir(tmp.path());
        for (mode, needle) in [(0o555, "remove "), (0o444, "stat "), (0o000, "open ")] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            let err = delete_profile_file(&dir, "swap", "swap", true)
                .await
                .unwrap_err();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(err.to_string().contains(needle), "mode {mode:o}: {err}");
        }
    }
}

#[tokio::test]
async fn profile_alias_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let m = config_err(
        profile(
            tmp.path(),
            "alias",
            ProfileArgs {
                remove: true,
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("--remove"));

    write_aliases(tmp.path(), &[("x", "t")]);
    profile(
        tmp.path(),
        "alias",
        ProfileArgs {
            remove: true,
            name: s("missing"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(read_aliases(tmp.path()).contains_key("x"));
    profile(
        tmp.path(),
        "alias",
        ProfileArgs {
            remove: true,
            alias_name: s(" x "),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(read_aliases(tmp.path()).is_empty());

    let m = config_err(profile(tmp.path(), "alias", ProfileArgs::default()).await);
    assert!(m.contains("profile alias usage"));
    let m = config_err(
        profile(
            tmp.path(),
            "alias",
            ProfileArgs {
                name: s("t"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("profile alias usage"));
    let m = config_err(
        profile(
            tmp.path(),
            "alias",
            ProfileArgs {
                name: s("t"),
                secondary: s("tt"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("Alias target profile 't' not found"));

    write_profile(tmp.path(), "t", "name: t\n");
    profile(
        tmp.path(),
        "alias",
        ProfileArgs {
            name: s("t"),
            alias_name: s(" tt "),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read_aliases(tmp.path()).get("tt").map(String::as_str),
        Some("t")
    );
}

#[tokio::test]
async fn profile_rename_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let m = config_err(profile(tmp.path(), "rename", ProfileArgs::default()).await);
    assert!(m.contains("rename usage"));
    let m = config_err(
        profile(
            tmp.path(),
            "rename",
            ProfileArgs {
                name: s("old"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("rename usage"));
    let m = config_err(
        profile(
            tmp.path(),
            "rename",
            ProfileArgs {
                name: s("old"),
                secondary: s("new"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("Profile 'old' not found"));

    let source = "name: old\nmodel: m\n";
    let old_profile = write_profile(tmp.path(), "old", source);
    write_profile(tmp.path(), "taken", "name: taken\n");
    let m = config_err(
        profile(
            tmp.path(),
            "rename",
            ProfileArgs {
                name: s("old"),
                secondary: s("taken"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("already exists"));

    write_aliases(tmp.path(), &[("old", "old"), ("x", "old")]);
    write_active_profile_name(&pdir(tmp.path()), "old").unwrap();
    let before_aliases = read_aliases(tmp.path());
    let invalid_destination = profile(
        tmp.path(),
        "rename",
        ProfileArgs {
            name: s("old"),
            secondary: Some("n".repeat(512)),
            ..Default::default()
        },
    )
    .await;
    assert!(matches!(
        invalid_destination,
        Err(AgentError::Io(message)) if message.starts_with("rename ")
    ));
    assert_eq!(std::fs::read_to_string(&old_profile).unwrap(), source);
    assert_eq!(read_aliases(tmp.path()), before_aliases);
    assert_eq!(
        read_active_profile_name(&pdir(tmp.path())).as_deref(),
        Some("old")
    );
    profile(
        tmp.path(),
        "rename",
        ProfileArgs {
            name: s("old"),
            secondary: s("new"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!pdir(tmp.path()).join("old.yaml").exists());
    let v = load_profile_yaml(&pdir(tmp.path()).join("new.yaml")).unwrap();
    assert_eq!(v["name"].as_str(), Some("new"));
    assert_eq!(v["model"].as_str(), Some("m"));
    let aliases = read_aliases(tmp.path());
    assert!(!aliases.contains_key("old"));
    assert_eq!(aliases.get("new").map(String::as_str), Some("new"));
    assert_eq!(aliases.get("x").map(String::as_str), Some("new"));
    assert_eq!(
        read_active_profile_name(&pdir(tmp.path())).as_deref(),
        Some("new")
    );
}

#[tokio::test]
async fn profile_export_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let m = config_err(profile(tmp.path(), "export", ProfileArgs::default()).await);
    assert!(m.contains("no active profile"));
    let m = config_err(
        profile(
            tmp.path(),
            "export",
            ProfileArgs {
                name: s("nope"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("Profile 'nope' not found"));

    write_profile(tmp.path(), "work", "name: work\nmodel: m\n");
    let out = tmp.path().join("out.yaml");
    profile(
        tmp.path(),
        "export",
        ProfileArgs {
            name: s("work"),
            output: Some(out.to_str().unwrap().to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "name: work\nmodel: m\n"
    );

    write_active_profile_name(&pdir(tmp.path()), "work").unwrap();
    let out2 = tmp.path().join("out2.yaml");
    profile(
        tmp.path(),
        "export",
        ProfileArgs {
            output: Some(out2.to_str().unwrap().to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(out2.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn profile_delete_blocks_same_name_replacement_and_reloads_metadata_under_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let yaml = write_profile(tmp.path(), "swap", "name: orig\n");
    let err = delete_profile_file_with(&pdir(tmp.path()), "swap", "swap", |_| async {
        std::fs::remove_file(&yaml).unwrap();
        std::fs::write(&yaml, "name: replacement\n").unwrap();
        Ok(true)
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("changed before deletion"), "{err}");
    assert_eq!(std::fs::read_to_string(&yaml).unwrap(), "name: replacement\n");

    write_profile(tmp.path(), "other", "name: other\n");
    write_active_profile_name(&pdir(tmp.path()), "swap").unwrap();
    let mut stale = std::collections::BTreeMap::new();
    stale.insert("s".to_string(), "swap".to_string());
    delete_profile_locked_with(
        &pdir(tmp.path()),
        "swap",
        "swap",
        |_| async {
            write_aliases(tmp.path(), &[("s", "swap"), ("fresh", "other")]);
            Ok(true)
        },
        |dir| {
            retain_aliases_on_delete_in_dir(dir, &pdir(tmp.path()), &mut stale, "swap")?;
            clear_active_profile_on_delete_in_dir(dir, "swap");
            Ok(())
        },
    )
    .await
    .unwrap();
    assert!(!yaml.exists());
    assert_eq!(stale.get("fresh").map(String::as_str), Some("other"));
    assert_eq!(read_active_profile_name(&pdir(tmp.path())), None);
}

#[cfg(unix)]
#[tokio::test]
async fn profile_dir_lock_handles_contention_special_paths_and_errors() {
    use std::os::unix::fs::PermissionsExt;

    assert!(classify_flock_result(Ok(())).unwrap());
    assert!(!classify_flock_result(Err(rustix::io::Errno::WOULDBLOCK)).unwrap());
    assert!(classify_flock_result(Err(rustix::io::Errno::INVAL)).is_err());

    let tmp = tempfile::tempdir().unwrap();
    assert!(lock_profiles_dir_if_exists(&pdir(tmp.path())).await.unwrap().is_none());
    let file_dir = tmp.path().join("as_file");
    std::fs::write(&file_dir, "x").unwrap();
    assert!(lock_profiles_dir_if_exists(&file_dir).await.unwrap().is_none());

    let dir = pdir(tmp.path());
    std::fs::create_dir_all(&dir).unwrap();
    write_profile(tmp.path(), "lockee", "name: lockee\n");
    let fd = open_profiles_dir_nofollow(&dir, "lockee", "lockee").unwrap();
    let mut attempts = 0;
    let _held = acquire_dir_lock_with(fd, |_| {
        attempts += 1;
        Ok(attempts > 1)
    })
    .await
    .unwrap();
    assert_eq!(attempts, 2);

    let err_fd = open_profiles_dir_nofollow(&dir, "lockee", "lockee").unwrap();
    let err = acquire_dir_lock_with(err_fd, |_| Err(rustix::io::Errno::INVAL))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("lock profiles dir"), "{err}");

    let waiter_dir = dir.clone();
    let waiter = tokio::spawn(async move { lock_profiles_dir_if_exists(&waiter_dir).await });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    drop(_held);
    assert!(waiter.await.unwrap().unwrap().is_some());

    // SAFETY: geteuid takes no arguments and touches no memory.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::geteuid() != 0 } {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = lock_profiles_dir_if_exists(&dir).await.err().unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(err.to_string().contains("open "), "{err}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn profile_delete_action_surfaces_missing_and_invalid_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let dir = pdir(tmp.path());
    let aliases_path = profile_aliases_path(&dir);
    let mut empty = std::collections::BTreeMap::new();

    let err = delete_profile_action(&dir, &aliases_path, &mut empty, None, true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Missing profile name"), "{err}");

    let err = delete_profile_action(&dir, &aliases_path, &mut empty, Some("ghost"), true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");

    let link_root = tempfile::tempdir().unwrap();
    let link_dir = link_root.path().join("profiles_link");
    std::os::unix::fs::symlink(tmp.path(), &link_dir).unwrap();
    let err = delete_profile_action(&link_dir, &aliases_path, &mut empty, Some("ghost"), true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not a real directory"), "{err}");

    // SAFETY: geteuid takes no arguments and touches no memory.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::geteuid() != 0 } {
        std::fs::create_dir_all(&dir).unwrap();
        write_profile(tmp.path(), "locked", "name: locked\n");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = delete_profile_action(&dir, &aliases_path, &mut empty, Some("locked"), true)
            .await
            .unwrap_err();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(err.to_string().contains("open "), "{err}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn profile_delete_action_resolves_aliases_under_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = pdir(tmp.path());
    let aliases_path = profile_aliases_path(&dir);
    write_profile(tmp.path(), "stale", "name: stale\n");
    let fresh = write_profile(tmp.path(), "fresh", "name: fresh\n");
    write_active_profile_name(&dir, "fresh").unwrap();
    write_aliases(tmp.path(), &[("work", "stale"), ("keep", "stale")]);
    let mut stale_aliases = load_profile_aliases(&aliases_path).unwrap();

    let lock = lock_profiles_dir_if_exists(&dir).await.unwrap().unwrap();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (dir_clone, aliases_clone) = (dir.clone(), aliases_path.clone());
    let task = tokio::spawn(async move {
        ready_rx.await.unwrap();
        delete_profile_action(&dir_clone, &aliases_clone, &mut stale_aliases, Some("work"), true)
            .await
            .map(|()| stale_aliases)
    });
    let _ = ready_tx.send(());
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    write_aliases(tmp.path(), &[("work", "fresh"), ("keep", "stale")]);
    drop(lock);

    let final_aliases = task.await.unwrap().unwrap();
    assert!(!fresh.exists());
    assert!(dir.join("stale.yaml").exists());
    assert!(!final_aliases.contains_key("work"));
    assert_eq!(final_aliases.get("keep").map(String::as_str), Some("stale"));
    assert_eq!(read_active_profile_name(&dir), None);
}

#[cfg(unix)]
#[tokio::test]
async fn profile_delete_preserves_reassigned_alias_under_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = pdir(tmp.path());
    write_profile(tmp.path(), "old", "name: old\n");
    write_profile(tmp.path(), "other", "name: other\n");
    write_aliases(tmp.path(), &[("work", "old"), ("gone", "old")]);
    let mut aliases = std::collections::BTreeMap::new();
    let (resolved, target) = resolve_delete_profile_under_lock(&dir, &mut aliases, "work")
        .await
        .unwrap();
    assert_eq!(resolved, "old");

    let tmp_root = tmp.path().to_path_buf();
    confirm_and_delete_target_locked_with(
        &dir,
        "work",
        &resolved,
        target,
        move |_| async move {
            write_aliases(&tmp_root, &[("work", "other"), ("gone", "old")]);
            Ok(true)
        },
        |locked_dir| retain_aliases_on_delete_in_dir(locked_dir, &dir, &mut aliases, &resolved),
    )
    .await
    .unwrap();

    assert!(!dir.join("old.yaml").exists());
    let disk = load_profile_aliases(&profile_aliases_path(&dir)).unwrap();
    assert_eq!(disk.get("work").map(String::as_str), Some("other"));
    assert!(!disk.contains_key("gone"));
}

#[cfg(unix)]
#[test]
fn profile_aliases_dir_fd_guards_and_temp_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = pdir(tmp.path());
    std::fs::create_dir_all(&dir).unwrap();
    let fd = open_profiles_dir_fd(&dir).unwrap();
    assert!(load_profile_aliases_in_dir(&fd, &dir).unwrap().is_empty());

    let outside = tmp.path().join("outside.json");
    std::fs::write(&outside, "{}").unwrap();
    let aliases_path = profile_aliases_path(&dir);
    std::os::unix::fs::symlink(&outside, &aliases_path).unwrap();
    assert!(load_profile_aliases_in_dir(&fd, &dir).is_err());
    let mut map = std::collections::BTreeMap::from([("a".into(), "b".into())]);
    assert!(save_profile_aliases_in_dir(&fd, &dir, &map).is_err());
    assert!(!std::fs::read_dir(&dir).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".aliases.json.tmp")));

    std::fs::remove_file(&aliases_path).unwrap();
    std::fs::create_dir_all(&aliases_path).unwrap();
    assert!(load_profile_aliases_in_dir(&fd, &dir).is_err());
    assert!(save_profile_aliases_in_dir(&fd, &dir, &map).is_err());

    std::fs::remove_dir(&aliases_path).unwrap();
    std::fs::write(&aliases_path, "not json").unwrap();
    assert!(load_profile_aliases_in_dir(&fd, &dir).is_err());
    save_profile_aliases_in_dir(&fd, &dir, &map).unwrap();
    map = load_profile_aliases_in_dir(&fd, &dir).unwrap();
    assert_eq!(map.get("a").map(String::as_str), Some("b"));
}

#[cfg(unix)]
#[tokio::test]
async fn profile_aliases_and_target_pin_surface_permission_errors() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = pdir(tmp.path());
    let missing_err = delete_profile_action(&dir, &profile_aliases_path(&dir), &mut Default::default(), Some("../bad"), true)
        .await
        .unwrap_err();
    assert!(missing_err.to_string().contains("Invalid profile name"), "{missing_err}");

    // SAFETY: geteuid takes no arguments and touches no memory.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::geteuid() != 0 } {
        std::fs::create_dir_all(&dir).unwrap();
        let locked_yaml = write_profile(tmp.path(), "locked", "name: locked\n");
        std::fs::set_permissions(&locked_yaml, std::fs::Permissions::from_mode(0o000)).unwrap();
        let fd = open_profiles_dir_fd(&dir).unwrap();
        assert!(resolve_regular_profile_target(&fd, &dir, "locked", "locked").is_err());
        std::fs::set_permissions(&locked_yaml, std::fs::Permissions::from_mode(0o600)).unwrap();

        let aliases_path = profile_aliases_path(&dir);
        std::fs::write(&aliases_path, "{}").unwrap();
        std::fs::set_permissions(&aliases_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(load_profile_aliases_in_dir(&fd, &dir).is_err());
        std::fs::set_permissions(&aliases_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let map = std::collections::BTreeMap::from([("x".into(), "y".into())]);
        assert!(save_profile_aliases_in_dir(&fd, &dir, &map).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(ensure_aliases_target_writable(&fd, &aliases_path).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
