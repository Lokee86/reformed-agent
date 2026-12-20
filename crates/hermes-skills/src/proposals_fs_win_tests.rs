use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::OwnedHandle;

use super::*;

#[test]
fn profile_sync_retries_failed_parents_and_stops_at_the_windows_profile() {
    let home = Path::new(r"C:\Users\Fixture");
    let app = home.join("AppData");
    let state = app.join("Fictional green session");
    let skills = state.join("skills");
    for existing in [&app, &state, &skills] {
        for _ in 0..2 {
            let err = sync_from_profile(existing, Some(home.into()), |dir| {
                assert_eq!(dir, home);
                Err(std::io::ErrorKind::PermissionDenied.into())
            })
            .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        }
    }
    let mut visited = Vec::new();
    assert!(sync_from_profile(&skills, Some(home.into()), |dir| {
        visited.push(dir.to_owned());
        Ok(())
    })
    .unwrap());
    assert_eq!(visited, [home, &app, &state]);
    let err = sync_from_profile(&skills, Some(home.into()), |dir| {
        if dir == state {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    })
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn profile_sync_never_treats_another_profile_or_a_drive_root_as_its_base() {
    let home = Path::new(r"C:\Users\Fixture");
    let other = Path::new(r"C:\Users\Fixture2\skills");
    let unexpected = |_: &Path| -> std::io::Result<()> { panic!("outside the profile") };
    assert!(!sync_from_profile(home, None, unexpected).unwrap());
    assert!(!sync_from_profile(other, Some(home.into()), unexpected).unwrap());
    assert!(!sync_from_profile(other, Some(PathBuf::from(r"C:\")), unexpected).unwrap());
    assert!(sync_from_profile(home, Some(home.into()), unexpected).unwrap());
}

#[test]
fn covers_windows_proposal_fs_error_paths() {
    let base = tempfile::tempdir().unwrap();
    let reg_file = base.path().join("reg.txt");
    std::fs::write(&reg_file, "v1").unwrap();
    assert!(matches!(
        open_root_dir_handle(&reg_file),
        Err(ProposalError::UnsafeFile(_))
    ));

    let root = base.path().join("root");
    create_dir_private(&root).unwrap();
    let (root_dir, canon) = open_verified_dir_handle(&root).unwrap();

    // Pipe handle triggers real Win32 failures across GetFinalPathNameByHandleW,
    // NtCreateFile relative opens, and GetFileInformationByHandleEx.
    let (reader, _writer) = std::io::pipe().unwrap();
    let pipe_file = File::from(OwnedHandle::from(reader));
    assert!(matches!(
        final_path_from_handle(&pipe_file),
        Err(ProposalError::Io(_))
    ));
    assert!(matches!(
        checked_final_path_len(0, 8),
        Err(ProposalError::Io(_))
    ));
    assert!(matches!(
        checked_final_path_len(8, 8),
        Err(ProposalError::Io(_))
    ));
    assert!(matches!(
        nt_create_relative(
            &pipe_file,
            "child",
            FILE_READ_DATA | SYNCHRONIZE,
            FILE_OPEN,
            false
        ),
        Err(ProposalError::UnsafeFile(_))
    ));
    assert!(matches!(
        create_and_sync_temp(&pipe_file, b"x"),
        Err(ProposalError::UnsafeFile(_))
    ));
    assert!(matches!(
        acquire_skill_mutation_lock_at(&pipe_file, &canon, "s1"),
        Err(ProposalError::UnsafeFile(_))
    ));
    assert!(matches!(
        list_dir_entries_at(&pipe_file),
        Err(ProposalError::UnsafeFile(_))
    ));
    let mut words = vec![0u64; 16];
    assert!(matches!(
        read_dir_info_batch(&pipe_file, true, &mut words),
        Err(ProposalError::Io(_))
    ));

    // Relative FILE_CREATE on an existing file returns AlreadyExists.
    std::fs::write(root.join("exists.txt"), "old").unwrap();
    assert!(matches!(
        nt_create_relative(
            &root_dir,
            "exists.txt",
            FILE_GENERIC_WRITE | SYNCHRONIZE,
            FILE_CREATE,
            false
        ),
        Err(ProposalError::AlreadyExists(_))
    ));

    // Write failure on a read-only handle marks handle for delete and returns Io error.
    let ro_path = root.join("ro-temp.tmp");
    std::fs::write(&ro_path, "seed").unwrap();
    let mut ro_file = OpenOptions::new()
        .read(true)
        .access_mode(FILE_READ_DATA | DELETE | SYNCHRONIZE)
        .open(&ro_path)
        .unwrap();
    assert!(matches!(
        write_and_sync_temp_handle(&mut ro_file, b"fail"),
        Err(ProposalError::Io(_))
    ));
    drop(ro_file);

    // parse_dir_info_buffer: short buffer breaks cleanly, malformed odd/OOB name_len errors,
    // and invalid UTF-16 surrogate skips gracefully.
    let mut entries = Vec::new();
    parse_dir_info_buffer(&[0u8; 8], &mut entries).unwrap();
    assert!(entries.is_empty());

    let mut bad_buf = vec![0u8; DIR_INFO_HEADER_BYTES + 4];
    bad_buf[60..64].copy_from_slice(&3u32.to_le_bytes()); // odd name_len
    assert!(matches!(
        parse_dir_info_buffer(&bad_buf, &mut entries),
        Err(ProposalError::UnsafeFile(_))
    ));

    let mut surrogate_buf = vec![0u8; DIR_INFO_HEADER_BYTES + 2];
    surrogate_buf[60..64].copy_from_slice(&2u32.to_le_bytes());
    surrogate_buf[DIR_INFO_HEADER_BYTES..DIR_INFO_HEADER_BYTES + 2]
        .copy_from_slice(&0xD800u16.to_le_bytes());
    parse_dir_info_buffer(&surrogate_buf, &mut entries).unwrap();
    assert!(entries.is_empty());

    // Empty relative path rejected.
    assert!(matches!(
        open_regular_nofollow_contained_at(&root_dir, &[]),
        Err(ProposalError::UnsafeFile(_))
    ));

    // Invalid relative target name fails FileLinkInformation with nt_status_err.
    assert!(matches!(
        write_atomic_no_replace_at(&root_dir, None, "bad\\name", "id-1", b"data"),
        Err(ProposalError::Io(_))
    ));
    // Existing directory as destination fails initial nt_create_relative with UnsafeFile.
    std::fs::create_dir(root.join("dest-dir")).unwrap();
    assert!(matches!(
        write_atomic_replace_contained_at(&root_dir, &canon, None, "dest-dir", b"data"),
        Err(ProposalError::UnsafeFile(_))
    ));

    // Holding a non-delete-sharing handle on destination exercises FileRenameInformation
    // STATUS_SHARING_VIOLATION retries and final error cleanup.
    let locked_path = root.join("locked.txt");
    std::fs::write(&locked_path, "old").unwrap();
    let _holder = OpenOptions::new()
        .read(true)
        .share_mode(0x0000_0001) // FILE_SHARE_READ only (no FILE_SHARE_DELETE)
        .open(&locked_path)
        .unwrap();
    assert!(matches!(
        write_atomic_replace_contained_at(&root_dir, &canon, None, "locked.txt", b"new"),
        Err(ProposalError::Io(_))
    ));

    // open_subdir_at with create=true flushes parent directory; directory lock target fails lock open.
    assert!(open_subdir_at(&root_dir, "created-sub", true)
        .unwrap()
        .is_some());
    std::fs::create_dir_all(root.join(LOCKS_SUBDIR).join("dirlock.lock")).unwrap();
    assert!(matches!(
        acquire_skill_mutation_lock_at(&root_dir, &canon, "dirlock"),
        Err(ProposalError::UnsafeFile(_))
    ));
}
