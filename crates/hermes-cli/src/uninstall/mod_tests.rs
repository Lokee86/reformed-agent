use super::*;
use std::ffi::OsStr;

#[cfg(windows)]
#[test]
fn windows_uninstall_preview_preserves_a_marked_home_and_rejects_system_roots() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join(".reformed-agent");
    fs::create_dir(&home).unwrap();
    create_install_marker_exclusive(&home).unwrap();
    fs::write(home.join("notes.txt"), "keep").unwrap();
    let preview = uninstall_home_with_options(&home, UninstallOptions::default()).unwrap();
    assert!(preview.contains("would"), "{preview}");
    assert_eq!(fs::read_to_string(home.join("notes.txt")).unwrap(), "keep");
    let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    assert!(safety::is_protected_system_path(&system).unwrap());
    assert!(safety::is_protected_system_path(system.ancestors().last().unwrap()).unwrap());
    assert!(!safety::is_protected_system_path(&home).unwrap());

    let _lock = crate::test_env_lock::lock();
    let _restore = crate::test_env_lock::EnvGuard::capture(&["ProgramData"]);
    std::env::remove_var("ProgramData");
    assert!(!safety::is_protected_system_path(&home).unwrap());
    std::env::set_var("ProgramData", "   ");
    assert!(!safety::is_protected_system_path(&home).unwrap());
    std::env::set_var("ProgramData", dir.path());
    assert!(safety::is_protected_system_path(&home).unwrap());
}

#[cfg(windows)]
#[test]
fn windows_uninstall_removes_a_junction_without_touching_its_target() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join(".reformed-agent");
    fs::create_dir(&home).unwrap();
    create_install_marker_exclusive(&home).unwrap();
    let other = tempfile::tempdir().unwrap();
    let notes = other.path().join("notes.txt");
    fs::write(&notes, "keep").unwrap();
    let link = home.join("cache");
    crate::source_tree::tests::make_junction(&link, other.path());

    let options = UninstallOptions {
        yes: true,
        ..Default::default()
    };
    let locked = fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&link)
        .unwrap();
    let err = uninstall_home_with_options(&home, options).unwrap_err();
    assert!(matches!(err, AgentError::Io(ref message) if message.contains("cache")));
    assert_eq!(fs::read_to_string(&notes).unwrap(), "keep");
    drop(locked);

    uninstall_home_with_options(&home, options).unwrap();
    assert!(!link.try_exists().unwrap());
    assert_eq!(fs::read_to_string(notes).unwrap(), "keep");
}

#[cfg(windows)]
#[test]
fn windows_uninstall_removes_a_file_link_without_touching_its_target() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join(".reformed-agent");
    fs::create_dir(&home).unwrap();
    create_install_marker_exclusive(&home).unwrap();
    let notes = root.path().join("original.txt");
    fs::write(&notes, "keep").unwrap();
    let alias = home.join("notes.txt");
    if let Err(err) = std::os::windows::fs::symlink_file(&notes, &alias) {
        if err.raw_os_error() == Some(1314) && std::env::var_os("GITHUB_ACTIONS").is_none() {
            eprintln!("Skipping file link check without permission to create symlinks");
            return;
        }
        panic!("creating the file link failed: {err}");
    }
    assert!(alias.is_symlink());
    uninstall_home_with_options(
        &home,
        UninstallOptions {
            yes: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!alias.try_exists().unwrap());
    assert_eq!(fs::read_to_string(notes).unwrap(), "keep");
}

#[test]
fn remove_entry_no_follow_refuses_out_of_boundary_missing_depth_and_nested_mount() {
    let dir = tempfile::tempdir().unwrap();
    let boundary = fs::canonicalize(dir.path()).unwrap();
    #[cfg(unix)]
    let root_dev = {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(&boundary).unwrap().dev()
    };
    let mounts: HashSet<Vec<u8>> = HashSet::new();
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("keep.txt");
    fs::write(&outside_file, "safe").unwrap();

    let err = remove_entry_no_follow(
        &outside_file,
        &boundary,
        0,
        #[cfg(unix)]
        root_dev,
        &mounts,
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("escapes validated installation boundary"));
    assert!(outside_file.is_file());

    let missing = dir.path().join("does-not-exist");
    let io = remove_entry_no_follow(
        &missing,
        &boundary,
        0,
        #[cfg(unix)]
        root_dev,
        &mounts,
    )
    .unwrap_err();
    assert!(io.to_string().contains("Uninstall I/O error"));

    let depth_err = remove_entry_no_follow(
        &boundary,
        &boundary,
        MAX_RECURSION_DEPTH + 1,
        #[cfg(unix)]
        root_dev,
        &mounts,
    )
    .unwrap_err();
    assert!(depth_err.to_string().contains("maximum depth"));

    // Recursive error propagation when a nested child is a mount boundary.
    let sub = boundary.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let nested = sub.join("mounted.txt");
    fs::write(&nested, "keep").unwrap();
    let mut sub_mounts = HashSet::new();
    let canon_nested = fs::canonicalize(&nested).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        sub_mounts.insert(canon_nested.as_os_str().as_bytes().to_vec());
    }
    #[cfg(not(unix))]
    {
        sub_mounts.insert(canon_nested.as_os_str().as_encoded_bytes().to_vec());
    }
    assert!(remove_entry_no_follow(
        &sub,
        &boundary,
        0,
        #[cfg(unix)]
        root_dev,
        &sub_mounts,
    )
    .is_err());
    assert!(nested.is_file());
}

#[test]
fn exclusive_marker_creation_refuses_preexisting_file() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(REFORMED_INSTALL_MARKER), "existing").unwrap();
    assert!(create_install_marker_exclusive(dir.path()).is_err());
}

#[test]
fn ownership_validates_marker_file_type_and_gateway_pid() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join(".reformed-agent");
    fs::create_dir_all(&home).unwrap();

    // Directory at `.reformed-install` is rejected.
    let marker_dir = home.join(REFORMED_INSTALL_MARKER);
    fs::create_dir_all(&marker_dir).unwrap();
    assert!(validate_install_marker_file(&marker_dir).is_err());
    fs::remove_dir(&marker_dir).unwrap();

    // Unrecognised content in `.reformed-install` fails closed without legacy fallback.
    fs::write(home.join(REFORMED_INSTALL_MARKER), "wrong-content\n").unwrap();
    fs::write(home.join("config.yaml"), "model: local\n").unwrap();
    fs::write(home.join("state.db"), b"sqlite").unwrap();
    assert!(verify_positive_ownership(&home).is_err());

    // Markerless legacy home with config.yaml + state.db validates as LegacyHome.
    fs::remove_file(home.join(REFORMED_INSTALL_MARKER)).unwrap();
    assert_eq!(
        verify_positive_ownership(&home).unwrap(),
        OwnershipKind::LegacyHome
    );

    // Gateway PID validation: empty, non-numeric, zero fail; positive PID succeeds.
    fs::remove_file(home.join("config.yaml")).unwrap();
    fs::remove_file(home.join("state.db")).unwrap();
    let pid = home.join("gateway.pid");
    fs::write(&pid, "").unwrap();
    assert!(!is_valid_gateway_pid_file(&pid));
    fs::write(&pid, "not-a-pid").unwrap();
    assert!(!is_valid_gateway_pid_file(&pid));
    fs::write(&pid, "0").unwrap();
    assert!(!is_valid_gateway_pid_file(&pid));
    fs::write(&pid, "4242\n").unwrap();
    assert!(is_valid_gateway_pid_file(&pid));
    assert_eq!(
        verify_positive_ownership(&home).unwrap(),
        OwnershipKind::LegacyHome
    );

    assert!(name_matches(OsStr::new("state.db"), "state.db"));
}

#[test]
fn root_identity_mount_and_metadata_error_helpers_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let regular = dir.path().join("plain-file");
    fs::write(&regular, "x").unwrap();

    // Non-NotFound symlink_metadata error (ENOTDIR through regular file on Unix).
    #[cfg(unix)]
    assert!(validate_uninstall_target(&regular.join("child")).is_err());

    #[cfg(unix)]
    {
        let home = dir.path().join("home");
        let upstream = home.join(".hermes");
        let ok = home.join(".reformed-agent");
        fs::create_dir_all(&upstream).unwrap();
        fs::create_dir_all(&ok).unwrap();
        assert!(check_unix_inode_alias(
            &upstream,
            &upstream,
            std::slice::from_ref(&upstream),
            std::slice::from_ref(&home),
        )
        .is_err());
        assert!(check_unix_inode_alias(
            &ok,
            &ok,
            std::slice::from_ref(&upstream),
            std::slice::from_ref(&home),
        )
        .is_ok());

        assert!(check_unix_root_identity(&ok, Some((1, 2)), (1, 2), "before deletion").is_ok());
        assert!(check_unix_root_identity(&ok, Some((1, 2)), (1, 3), "before deletion").is_err());
        assert!(check_unix_parent_dev(&ok, 10, 10).is_ok());
        assert!(check_unix_parent_dev(&ok, 10, 11).is_err());
    }

    let mountinfo = b"22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
                      30 22 8:2 / /home rw - ext4 /dev/sda2 rw\n\
                      45 22 8:2 /u/.hermes/sub /tmp/alias rw - ext4 /dev/sda2 rw\n";
    let entries = mounts::parse_mountinfo_entries(mountinfo).unwrap();
    let targets: HashSet<Vec<u8>> = entries.iter().map(|e| e.mount_point.clone()).collect();
    let prefixes = vec![b"/home/u/.hermes".to_vec()];
    let exacts = vec![b"/home".to_vec()];

    // Mount point refusal.
    assert!(check_linux_root_mounts(
        Path::new("/home"),
        Path::new("/home"),
        b"/home",
        &entries,
        &targets,
        &prefixes,
        &exacts,
    )
    .is_err());
    // Bind-mount alias refusal.
    assert!(check_linux_root_mounts(
        Path::new("/tmp/alias/nested"),
        Path::new("/tmp/alias/nested"),
        b"/tmp/alias/nested",
        &entries,
        &targets,
        &prefixes,
        &exacts,
    )
    .is_err());
    // Missing containing mount error refusal.
    assert!(check_linux_root_mounts(
        Path::new("/unmounted"),
        Path::new("/unmounted"),
        b"/unmounted",
        &[],
        &HashSet::new(),
        &prefixes,
        &exacts,
    )
    .is_err());
    // Normal home succeeds.
    assert!(check_linux_root_mounts(
        Path::new("/home/u/.reformed-agent"),
        Path::new("/home/u/.reformed-agent"),
        b"/home/u/.reformed-agent",
        &entries,
        &targets,
        &prefixes,
        &exacts,
    )
    .is_ok());
}
