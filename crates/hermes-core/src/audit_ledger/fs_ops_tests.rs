use super::*;

#[test]
fn effective_parent_and_durable_dir_creation_handle_relative_paths() {
    assert_eq!(effective_parent(Path::new("ledger.ndjson")), Path::new("."));
    assert_eq!(
        effective_parent(Path::new("sub/ledger.ndjson")),
        Path::new("sub")
    );
    assert!(sync_parent_dir(Path::new("ledger.ndjson")).is_ok());

    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("a").join("b").join("c");
    // Simulate interrupted prior creation (parent dirs exist already) and retry.
    fs::create_dir_all(dir.path().join("a").join("b")).unwrap();
    create_dir_all_durable(&nested).unwrap();
    assert!(nested.is_dir());
    // Retry on fully existing nested directory must also sync ancestors cleanly.
    create_dir_all_durable(&nested).unwrap();
    // Empty path normalizes to `.` for both sync_dir and create_dir_all_durable.
    sync_dir(Path::new("")).unwrap();
    create_dir_all_durable(Path::new("")).unwrap();
    // Parent being a regular file surfaces a real creation error.
    let blocker = dir.path().join("blocker");
    fs::write(&blocker, b"file").unwrap();
    assert!(create_dir_all_durable(&blocker.join("child")).is_err());
    // Single-component relative path exercises the root-parent break in missing_ancestors_with.
    assert!(create_dir_all_durable(Path::new(".")).is_ok());
    assert_eq!(
        missing_ancestors_with(Path::new("single_rel"), |_| false),
        vec![std::path::PathBuf::from("single_rel")]
    );

    // Relative paths include `.` in the ancestor sync chain, and sync errors propagate.
    let mut synced = Vec::new();
    sync_existing_ancestors(Path::new("a/b/c"), |p| {
        synced.push(p.to_path_buf());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        synced,
        vec![
            std::path::PathBuf::from("a/b/c"),
            std::path::PathBuf::from("a/b"),
            std::path::PathBuf::from("a"),
            std::path::PathBuf::from("."),
        ]
    );
    let mut dot_synced = Vec::new();
    sync_existing_ancestors(Path::new("."), |p| {
        dot_synced.push(p.to_path_buf());
        Ok(())
    })
    .unwrap();
    assert_eq!(dot_synced, vec![std::path::PathBuf::from(".")]);

    let mut before_err = Vec::new();
    let err = sync_existing_ancestors(Path::new("a/b/c"), |p| {
        before_err.push(p.to_path_buf());
        if p == Path::new("a") {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
        }
        Ok(())
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(before_err.len(), 3);
}

#[cfg(unix)]
#[test]
fn unix_error_mapping_and_rename_cleanup_cover_fail_closed_paths() {
    assert_eq!(
        map_artifact_io_err(io::Error::from_raw_os_error(libc::ELOOP), "d").0,
        "artifact_symlink_prohibited"
    );
    assert_eq!(
        map_artifact_io_err(io::Error::from_raw_os_error(libc::ENOENT), "d").0,
        "artifact_missing"
    );
    assert_eq!(
        map_artifact_io_err(io::Error::from_raw_os_error(libc::ENOTDIR), "d").0,
        "artifact_not_regular_file"
    );
    assert_eq!(
        map_artifact_io_err(io::Error::from_raw_os_error(libc::EACCES), "d").0,
        "artifact_read_error"
    );
    assert!(c_name("bad\0name").is_err());

    let dir = tempfile::tempdir().unwrap();
    let digest = "a".repeat(64);
    let sha_dir = dir.path().join("artifacts").join("sha256");
    fs::create_dir_all(sha_dir.join(&digest)).unwrap();
    assert!(write_artifact_anchored(dir.path(), &digest, b"payload").is_err());
    let leftovers: Vec<_> = fs::read_dir(&sha_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp file must be unlinked on error");

    // Cover open_root_dir empty/symlink/missing, is_symlink_at missing, ensure_dir_at error,
    // fsync_fd error on /dev/null, and deterministic write_artifact_anchored openat failure.
    assert!(open_root_dir(Path::new("")).is_ok());
    assert!(open_root_dir(&dir.path().join("does-not-exist")).is_err());
    let link_root = dir.path().join("link-root");
    std::os::unix::fs::symlink(dir.path(), &link_root).unwrap();
    assert_eq!(
        open_root_dir(&link_root).unwrap_err().raw_os_error(),
        Some(libc::ELOOP)
    );
    let root_fd = open_root_dir(dir.path()).unwrap();
    let missing_c = c_name("no-such-entry").unwrap();
    assert!(!is_symlink_at(root_fd.as_fd(), &missing_c));
    assert!(ensure_dir_at(root_fd.as_fd(), "a/b").is_err());
    let devnull = File::open("/dev/null").unwrap();
    assert!(fsync_fd(devnull.as_fd()).is_err());

    let ro_root = dir.path().join("ro-root");
    let ro_sha = ro_root.join("artifacts").join("sha256");
    fs::create_dir_all(&ro_sha).unwrap();
    // Deterministic openat failure (non-existent subdirectory component in temp name) works even as root.
    assert!(write_artifact_anchored(&ro_root, "missing/sub", b"payload").is_err());
}

#[cfg(not(unix))]
#[test]
fn non_unix_artifact_missing_and_rename_cleanup_paths() {
    let dir = tempfile::tempdir().unwrap();
    let digest = "b".repeat(64);
    let sha_dir = dir.path().join("artifacts").join("sha256");
    fs::create_dir_all(&sha_dir).unwrap();
    // Missing artifact surfaces artifact_missing.
    assert_eq!(
        open_artifact_readonly(dir.path(), &digest).unwrap_err().0,
        "artifact_missing"
    );
    // Target being a directory forces artifact_not_regular_file on read and rename failure + temp cleanup on write.
    fs::create_dir_all(sha_dir.join(&digest)).unwrap();
    assert_eq!(
        open_artifact_readonly(dir.path(), &digest).unwrap_err().0,
        "artifact_not_regular_file"
    );
    assert!(write_artifact_anchored(dir.path(), &digest, b"payload").is_err());
    let leftovers: Vec<_> = fs::read_dir(&sha_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp file must be unlinked on error");

    // NTFS directory junction (no admin required on Windows) exercises symlink/reparse rejection.
    #[cfg(windows)]
    {
        let j_root = dir.path().join("junction-root");
        let target_dir = dir.path().join("real-artifacts");
        fs::create_dir_all(&j_root).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let junction = j_root.join("artifacts");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J must succeed");
        assert_eq!(
            open_artifact_readonly(&j_root, &digest).unwrap_err().0,
            "artifact_symlink_prohibited"
        );
        assert!(write_artifact_anchored(&j_root, &digest, b"payload")
            .unwrap_err()
            .contains("symlinks"));
        let _ = fs::remove_dir(&junction);
    }
}
