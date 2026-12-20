#[test]
fn write_deny_expands_tilde_against_home_root() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("home");

    assert!(is_write_denied_with_roots(
        Path::new("~/.ssh/id_rsa"),
        Some(&home),
        None
    ));
    assert!(is_write_denied_with_roots(
        Path::new("~/.netrc"),
        Some(&home),
        None
    ));
}

#[test]
fn write_safe_root_sandboxes_non_static_paths() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let safe_root = tmp.path().join("workspace");
    let outside = tmp.path().join("other/file.txt");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&safe_root).expect("safe root");

    assert!(!is_write_denied_with_roots_and_safe_root(
        &safe_root,
        Some(&home),
        None,
        Some(&safe_root)
    ));
    assert!(!is_write_denied_with_roots_and_safe_root(
        &safe_root.join("subdir/file.txt"),
        Some(&home),
        None,
        Some(&safe_root)
    ));
    assert!(is_write_denied_with_roots_and_safe_root(
        &outside,
        Some(&home),
        None,
        Some(&safe_root)
    ));
    assert!(is_write_denied_with_roots_and_safe_root(
        &home.join(".ssh/id_rsa"),
        Some(&home),
        None,
        Some(&home)
    ));
}

#[test]
fn write_deny_judges_the_path_after_folding_dots_and_separators() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("home");

    for path in [
        #[cfg(not(windows))] // Two leading separators name a network share on Windows.
        "//etc/passwd",
        "/etc//passwd",
        "/etc/./shadow",
        "/etc/../etc/sudoers.d/x",
        "/tmp/../etc/systemd/system/evil.service",
        "/etc/nonexistent/../hosts",
    ] {
        assert!(
            is_write_denied_with_roots(Path::new(path), Some(&home), None),
            "{path} should be denied"
        );
    }
    assert!(is_write_denied_with_roots(
        &home.join("project/../.ssh/authorized_keys"),
        Some(&home),
        None
    ));
    assert!(is_write_denied_with_roots(
        Path::new("~/project/../.netrc"),
        Some(&home),
        None
    ));
    assert!(!is_write_denied_with_roots(
        &home.join("project/./src/../main.rs"),
        Some(&home),
        None
    ));
}

#[cfg(unix)]
#[test]
fn write_deny_refuses_device_and_kernel_pseudo_filesystems() {
    let denied = |path: &str| is_write_denied_with_roots(Path::new(path), None, None);
    for path in [
        "/dev/null",
        "/dev/zero",
        "/proc/sysrq-trigger",
        "/proc/sys/vm/drop_caches",
        "/sys/kernel/debug",
        "/dev",
        "/DEV/sda",
        // The `/dev/shm` exemption covers nothing else.
        "/dev/shmx",
        "/dev/shm/../null",
        "//dev/shm/../../dev/sda",
        "/dev/mqueue/q",
    ] {
        assert!(denied(path), "{path} should be denied");
    }
    // A relative path that climbs from the working folder into `/proc`.
    assert!(denied(
        format!("{}proc/sysrq-trigger", "../".repeat(64)).as_str()
    ));
    for path in ["/dev/shm/hermes-scratch.txt", "/devices/x", "/sysroot/x"] {
        assert!(!denied(path), "{path} should be allowed");
    }
}

#[test]
fn windows_device_namespaces_and_dos_device_names_are_detected() {
    for path in [
        r"\\.\PhysicalDrive0",
        r"\\.\NUL",
        r"\\.\pipe\hermes",
        "//./NUL",
        r"\\.",
        r"\\?",
        r"\\?\abé",
        r"\\?\🦀x",
        r"\\?\GLOBALROOT\Device\Harddisk0\Partition1",
        r"\\?\globalroot\Device\Null",
        "//?/GLOBALROOT/Device/Null",
        r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\file.txt",
        r"\\?\NUL",
        r"C:\tmp\NUL",
        r"C:\tmp\nul.txt",
        r"C:\tmp\CON",
        r"C:\tmp\con .log",
        r"C:\tmp\CONIN$",
        r"C:\tmp\conout$.txt",
        r"C:\tmp\PRN",
        r"C:\tmp\AUX:stream",
        r"C:\tmp\COM1",
        r"C:\tmp\com9.txt",
        r"C:\tmp\COM¹.txt",
        r"C:\tmp\com³",
        r"C:\tmp\LPT1",
        r"C:\tmp\lpt9.log",
        r"C:\tmp\LPT².txt",
        r"C:\tmp\NUL\child.txt",
        r"\\?\C:\tmp\NUL.txt",
    ] {
        assert!(
            is_windows_device_form(Path::new(path)),
            "{path} should be detected as a Windows device path"
        );
    }
    for path in [
        r"C:\tmp\notes.txt",
        r"C:\tmp\null.txt",
        r"C:\tmp\console.rs",
        r"C:\tmp\com0.txt",
        r"C:\tmp\com10.txt",
        r"C:\tmp\lpt0.txt",
        r"C:\tmp\éa1",
        r"\\?\C:\Users\demo\notes.txt",
        r"\\?\UNC\server\share\notes.txt",
    ] {
        assert!(
            !is_windows_device_form(Path::new(path)),
            "{path} should be allowed"
        );
    }
    #[cfg(windows)]
    {
        for path in [
            r"\\.\NUL",
            r"\\?\GLOBALROOT\Device\Null",
            r"C:\tmp\NUL",
            r"C:\tmp\COM1.txt",
        ] {
            assert!(
                is_write_denied_with_roots(Path::new(path), None, None),
                "{path} should be write-denied on Windows"
            );
            let err = CredentialGuard::path_only()
                .check_write_access(Path::new(path), "")
                .expect_err(path);
            assert!(
                err.to_string()
                    .contains("device or kernel pseudo-filesystem"),
                "{err}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn write_deny_follows_links_into_pseudo_filesystems() {
    let tmp = tempfile::tempdir().expect("tempdir");
    for (name, target) in [
        ("alias", "/dev/null"),
        ("devdir", "/dev"),
        ("pts", "/dev/pts"),
    ] {
        std::os::unix::fs::symlink(target, tmp.path().join(name)).expect("symlink");
    }
    // `pts` dangles where there is no `/dev/pts` (macOS), and is refused as unjudgeable.
    assert!(is_write_denied_with_roots(
        &tmp.path().join("pts/../null"),
        None,
        None
    ));
    // `devdir/new` is a move or write into `/dev` through a linked folder.
    for name in ["alias", "devdir/new"] {
        let path = tmp.path().join(name);
        assert!(is_write_denied_with_roots(&path, None, None), "{name}");
        let err = CredentialGuard::path_only()
            .check_write_access(&path, "")
            .expect_err(name);
        assert!(
            err.to_string()
                .contains("device or kernel pseudo-filesystem"),
            "{err}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn write_deny_keeps_dev_shm_writable_but_not_its_links_to_devices() {
    let scratch = tempfile::tempdir_in("/dev/shm").expect("/dev/shm scratch");
    std::os::unix::fs::symlink("/dev/null", scratch.path().join("nl")).expect("symlink");
    std::os::unix::fs::symlink("/dev/pts", scratch.path().join("pts")).expect("symlink");
    let denied = |name: &str| is_write_denied_with_roots(&scratch.path().join(name), None, None);
    assert!(!denied("notes.txt"));
    assert!(denied("nl"));
    assert!(denied("pts/../null"));
}

#[cfg(unix)]
#[test]
fn write_deny_follows_symlinked_parents() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    for dir in [home.join(".ssh"), workspace.clone(), outside.clone()] {
        std::fs::create_dir_all(dir).expect("dir");
    }
    std::os::unix::fs::symlink(home.join(".ssh"), workspace.join("keys")).expect("symlink");
    std::os::unix::fs::symlink(&outside, workspace.join("escape")).expect("symlink");

    assert!(is_write_denied_with_roots(
        &workspace.join("keys/authorized_keys"),
        Some(&home),
        None
    ));
    // The write creates `missing`, so `missing/..` is the workspace and
    // `keys` is followed.
    assert!(is_write_denied_with_roots(
        &workspace.join("missing/../keys/config"),
        Some(&home),
        None
    ));
    // A link out of the safe root does not keep its writes inside it.
    assert!(is_write_denied_with_roots_and_safe_root(
        &workspace.join("escape/file.txt"),
        Some(&home),
        None,
        Some(&workspace)
    ));
    assert!(!is_write_denied_with_roots_and_safe_root(
        &workspace.join("src/new/file.txt"),
        Some(&home),
        None,
        Some(&workspace)
    ));
}

#[cfg(unix)]
#[test]
fn write_deny_refuses_a_dangling_symlink_whose_target_it_cannot_judge() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let link = tmp.path().join("notes.txt");
    // Writing through the link would create the missing target.
    std::os::unix::fs::symlink(home.join(".ssh/authorized_keys"), &link).expect("symlink");
    assert!(is_write_denied_with_roots(&link, Some(&home), None));
}

#[cfg(unix)]
#[test]
fn write_deny_refuses_a_symlink_that_resolves_only_once_the_write_creates_a_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("work");
    std::fs::create_dir_all(home.join(".ssh")).expect("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    // `keys` resolves to the home's `.ssh` once the write has created
    // `missing` on its way through `missing/..`.
    std::os::unix::fs::symlink(
        workspace.join("missing/../../home/.ssh"),
        workspace.join("keys"),
    )
    .expect("symlink");
    assert!(is_write_denied_with_roots(
        &workspace.join("missing/../keys/config"),
        Some(&home),
        None
    ));
}
