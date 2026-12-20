use super::*;
use std::os::unix::fs::symlink;

#[test]
fn covers_unix_proposal_fs_error_paths() {
    let base = tempfile::tempdir().unwrap();
    let missing = base.path().join("nope");
    assert!(matches!(
        open_dir_nofollow(&missing),
        Err(ProposalError::Io(_))
    ));

    let reg = base.path().join("reg.txt");
    fs::write(&reg, "x").unwrap();
    assert!(matches!(
        open_dir_nofollow(&reg),
        Err(ProposalError::UnsafeFile(_))
    ));

    let root = base.path().join("root");
    create_dir_private(&root).unwrap();
    let (root_dir, canon) = open_verified_dir_handle(&root).unwrap();
    assert!(matches!(
        open_regular_nofollow_contained_at(&root_dir, &[]),
        Err(ProposalError::UnsafeFile(_))
    ));

    symlink(&reg, root.join("sym.md")).unwrap();
    assert!(matches!(
        open_regular_nofollow_contained_at(&root_dir, &["sym.md"]),
        Err(ProposalError::UnsafeFile(_))
    ));

    let locks = root.join(LOCKS_SUBDIR);
    create_dir_private(&locks).unwrap();
    symlink(&reg, locks.join("symlock.lock")).unwrap();
    assert!(matches!(
        acquire_skill_mutation_lock_at(&root_dir, &canon, "symlock"),
        Err(ProposalError::UnsafeFile(_))
    ));

    fs::create_dir(locks.join("dirlock.lock")).unwrap();
    assert!(matches!(
        acquire_skill_mutation_lock_at(&root_dir, &canon, "dirlock"),
        Err(ProposalError::Io(_))
    ));

    fs::create_dir(root.join("dest-dir")).unwrap();
    assert!(matches!(
        write_atomic_replace_contained_at(&root_dir, &canon, None, "dest-dir", b"hi"),
        Err(ProposalError::UnsafeFile(_))
    ));

    let fifo_lock = locks.join("fifolock.lock");
    let c_fifo = CString::new(fifo_lock.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path in tempdir.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    assert!(matches!(
        acquire_skill_mutation_lock_at(&root_dir, &canon, "fifolock"),
        Err(ProposalError::UnsafeFile(_))
    ));

    // Group/world-writable directories must be rejected as non-owner-only trust boundaries.
    {
        use std::os::unix::fs::PermissionsExt;
        let world_dir = base.path().join("world");
        create_dir_private(&world_dir).unwrap();
        fs::set_permissions(&world_dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            open_verified_dir_handle(&world_dir),
            Err(ProposalError::UnsafeFile(_))
        ));
        let world_sub = root.join("world-sub");
        create_dir_private(&world_sub).unwrap();
        fs::set_permissions(&world_sub, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(matches!(
            open_subdir_at(&root_dir, "world-sub", false),
            Err(ProposalError::UnsafeFile(_))
        ));
        fs::set_permissions(&world_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&world_sub, fs::Permissions::from_mode(0o700)).unwrap();

        // Owner-controlled dir containing a world-writable (0o666) or hard-linked file must fail.
        let writable_file = root.join("writable.md");
        fs::write(&writable_file, "v1").unwrap();
        fs::set_permissions(&writable_file, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(matches!(
            open_regular_nofollow_contained_at(&root_dir, &["writable.md"]),
            Err(ProposalError::UnsafeFile(_))
        ));
        assert!(matches!(
            write_atomic_replace_contained_at(&root_dir, &canon, None, "writable.md", b"v2"),
            Err(ProposalError::UnsafeFile(_))
        ));
        fs::set_permissions(&writable_file, fs::Permissions::from_mode(0o600)).unwrap();

        let linked_a = root.join("linked-a.md");
        let linked_b = root.join("linked-b.md");
        fs::write(&linked_a, "v1").unwrap();
        fs::hard_link(&linked_a, &linked_b).unwrap();
        assert!(matches!(
            open_regular_nofollow_contained_at(&root_dir, &["linked-a.md"]),
            Err(ProposalError::UnsafeFile(_))
        ));
        assert!(matches!(
            write_atomic_replace_contained_at(&root_dir, &canon, None, "linked-a.md", b"v2"),
            Err(ProposalError::UnsafeFile(_))
        ));

        // Simulate crash immediately after linkat and before unlinkat (nlink == 2 with .prop-<hex>.tmp):
        // reading the published marker/record MUST reconcile/unlink the orphaned temp alias and succeed,
        // while leaving an unrelated .prop-<hex>.tmp (different inode) untouched.
        let crash_marker = root.join("consumed-crash.used");
        let orphan_tmp = root.join(".prop-0123456789abcdef0123456789abcdef.tmp");
        let other_tmp = root.join(".prop-ffffffffffffffffffffffffffffffff.tmp");
        fs::write(&crash_marker, "digest").unwrap();
        fs::write(&other_tmp, "unrelated").unwrap();
        fs::hard_link(&crash_marker, &orphan_tmp).unwrap();
        assert_eq!(fs::metadata(&crash_marker).unwrap().nlink(), 2);
        let recovered = open_regular_nofollow_contained_at(&root_dir, &["consumed-crash.used"])
            .expect("orphaned temp alias should be reconciled on read")
            .expect("marker exists");
        assert_eq!(recovered.metadata().unwrap().nlink(), 1);
        assert!(!orphan_tmp.exists());
        assert!(other_tmp.exists());
        fs::remove_file(&other_tmp).unwrap();
    }

    // Privilege-aware read-only directory tests (root/CAP_DAC_OVERRIDE bypasses 0o500).
    // SAFETY: geteuid has no safety preconditions.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::geteuid() } != 0 {
        use std::os::unix::fs::PermissionsExt;
        let ro_dir = base.path().join("ro");
        fs::create_dir(&ro_dir).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let ro_fd = open_dir_nofollow(&ro_dir).unwrap();
        assert!(matches!(
            open_subdir_at(&ro_fd, "child", true),
            Err(ProposalError::Io(_))
        ));
        assert!(matches!(
            write_temp_in_dir(&ro_fd, b"x"),
            Err(ProposalError::Io(_))
        ));
        // On Linux, O_TMPFILE returns None on read-only dir and falls back to linkat (which errors).
        assert!(matches!(
            write_atomic_no_replace_at(&ro_fd, None, "fallback.txt", "id-ro", b"x"),
            Err(ProposalError::Io(_))
        ));

        // Non-searchable dir (0o000) triggers EACCES in open_subdir_at and open_regular_nofollow_contained_at.
        let ns_dir = base.path().join("nosearch");
        fs::create_dir(&ns_dir).unwrap();
        fs::write(ns_dir.join("file.md"), "v1").unwrap();
        fs::set_permissions(&ns_dir, fs::Permissions::from_mode(0o400)).unwrap();
        let ns_fd = open_dir_nofollow(&ns_dir).unwrap();
        assert!(matches!(
            open_subdir_at(&ns_fd, "sub", false),
            Err(ProposalError::Io(_))
        ));
        assert!(matches!(
            open_regular_nofollow_contained_at(&ns_fd, &["file.md"]),
            Err(ProposalError::Io(_))
        ));
        fs::set_permissions(&ns_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    // Pipe/regular fd triggers real openat(".") ENOTDIR, fdopendir ENOTDIR, check_readdir_end error,
    // write_and_sync_temp_fd failure, non-UTF-8 entry skipping, and linkat/renameat ENOENT failures.
    let reg_fd = File::open(&reg).unwrap();
    assert!(matches!(
        list_dir_entries_at(&reg_fd),
        Err(ProposalError::Io(_))
    ));
    // SAFETY: reg_fd is an open valid file descriptor; dup returns a new descriptor owned by read_dir_entries_from_fd.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let dup_reg = unsafe { libc::dup(reg_fd.as_raw_fd()) };
    assert!(dup_reg >= 0);
    assert!(matches!(
        read_dir_entries_from_fd(dup_reg, &root_dir),
        Err(ProposalError::Io(_))
    ));
    assert!(matches!(
        check_readdir_end(std::io::Error::from_raw_os_error(libc::EIO)),
        Err(ProposalError::Io(_))
    ));
    let ro_tmp = File::open(&reg).unwrap();
    let c_ro_tmp = to_cstring("nonexistent-tmp").unwrap();
    assert!(matches!(
        write_and_sync_temp_fd(&root_dir, &c_ro_tmp, ro_tmp, b"fail"),
        Err(ProposalError::Io(_))
    ));
    #[cfg(target_os = "linux")]
    {
        use std::ffi::OsStr;
        let bad_name = OsStr::from_bytes(b"bad\xffutf8.txt");
        let bad_path = root.join(bad_name);
        fs::write(&bad_path, "x").unwrap();
        let entries_with_bad = list_dir_entries_at(&root_dir).unwrap();
        assert!(!entries_with_bad.iter().any(|(n, _)| n.contains("utf8")));
        let _ = fs::remove_file(&bad_path);

        let mut ro_anon = File::open(&reg).unwrap();
        assert!(matches!(
            write_and_sync_anon(&mut ro_anon, b"fail"),
            Err(ProposalError::Io(_))
        ));
        assert!(
            classify_tmpfile_linkat_err(std::io::Error::from_raw_os_error(libc::EXDEV), "id")
                .is_none()
        );
        assert!(matches!(
            classify_tmpfile_linkat_err(std::io::Error::from_raw_os_error(libc::EIO), "id"),
            Some(Err(ProposalError::Io(_)))
        ));
    }
    let c_missing_dir = to_cstring("no-such-dir/dest.txt").unwrap();
    assert!(matches!(
        write_atomic_no_replace_linkat(&root_dir, &c_missing_dir, "id-bad", b"x"),
        Err(ProposalError::Io(_))
    ));
    assert!(matches!(
        write_atomic_replace_contained_at(&root_dir, &canon, None, "no-such-dir/dest.txt", b"x"),
        Err(ProposalError::Io(_))
    ));

    // Cover linkat fallback (success + AlreadyExists), rel_dir writes, verify_temp_identity
    // mismatch, and list_subdir_names_at skipping non-directory entries.
    let c_first = to_cstring("linkat-a.txt").unwrap();
    write_atomic_no_replace_linkat(&root_dir, &c_first, "id-1", b"one").unwrap();
    assert!(matches!(
        write_atomic_no_replace_linkat(&root_dir, &c_first, "id-1", b"two"),
        Err(ProposalError::AlreadyExists(_))
    ));
    write_atomic_no_replace_at(&root_dir, Some("sub-no-rep"), "a.txt", "id-2", b"x").unwrap();
    let replaced =
        write_atomic_replace_contained_at(&root_dir, &canon, Some("sub-rep"), "b.txt", b"y")
            .unwrap();
    assert!(replaced.ends_with("sub-rep/b.txt"));
    let other_file = File::open(root.join("linkat-a.txt")).unwrap();
    let c_other = to_cstring("sym.md").unwrap();
    assert!(matches!(
        verify_temp_identity(&root_dir, &c_other, &other_file),
        Err(ProposalError::UnsafeFile(_))
    ));
    let entries = list_dir_entries_at(&root_dir).unwrap();
    assert!(entries.iter().any(|(n, d)| n == "sub-no-rep" && *d));
    assert!(entries.iter().any(|(n, d)| n == "linkat-a.txt" && !*d));
}
