use std::path::Path;

use super::*;

#[cfg(windows)]
#[test]
fn windows_discovery_ancestry_and_acl_hardening() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD, FILE_READ_DATA, READ_CONTROL, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::SystemServices::{
        ACCESS_ALLOWED_ACE_TYPE, ACCESS_ALLOWED_CALLBACK_ACE_TYPE, ACCESS_DENIED_ACE_TYPE,
    };

    let tmp = tempfile::tempdir().expect("tempdir");

    // Trusted absence under a trusted Windows system directory returns Ok(None).
    let system = super::windows::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_System)
        .expect("resolve system directory");
    let etc = system.join(r"drivers\etc");
    let trusted_absent = etc.join("reformed-agent-absent.json");
    assert_eq!(
        SystemPolicyFs.verify_and_read(&trusted_absent, MAX_POLICY_BYTES),
        Ok(None)
    );
    let trusted_absent_dir = etc.join(r"reformed-agent-absent-dir\policy.json");
    assert_eq!(
        SystemPolicyFs.verify_and_read(&trusted_absent_dir, MAX_POLICY_BYTES),
        Ok(None)
    );
    assert!(matches!(
        SystemPolicyFs.verify_and_read(&etc.join(r"..\etc\policy.json"), MAX_POLICY_BYTES),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    assert!(matches!(
        SystemPolicyFs.verify_and_read(system.ancestors().last().unwrap(), MAX_POLICY_BYTES),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    assert!(matches!(
        SystemPolicyFs.verify_and_read(&etc.join(r"services\policy.json"), MAX_POLICY_BYTES),
        Err(ManagedPolicyError::UnsafeFileType(_))
    ));

    let services = etc.join("services");
    assert!(SystemPolicyFs
        .verify_and_read(&services, MAX_POLICY_BYTES)
        .expect("read trusted Windows services")
        .is_some());
    assert!(matches!(
        SystemPolicyFs.verify_and_read(&services, 1),
        Err(ManagedPolicyError::TooLarge { .. })
    ));

    // Real NTFS directory junction must be opened with FILE_OPEN_REPARSE_POINT and rejected.
    let junc_target = tmp.path().join("target_dir");
    std::fs::create_dir_all(&junc_target).expect("create target_dir");
    let junc_link = tmp.path().join("junc_dir");
    let mk = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junc_link)
        .arg(&junc_target)
        .output()
        .expect("run mklink /J");
    assert!(mk.status.success(), "mklink /J failed: {:?}", mk);
    assert!(super::windows::open_dir_for_identity(&junc_target).is_some());
    assert!(super::windows::open_dir_for_identity(&junc_link).is_none());
    let tmp_handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
        .open(tmp.path())
        .expect("open tmp dir");
    for name in [String::new(), "bad\0name".into(), "a".repeat(32_768)] {
        assert!(matches!(
            super::windows::nt_open_relative(Some(&tmp_handle), std::ffi::OsStr::new(&name), false),
            Err(ManagedPolicyError::Unreadable(_))
        ));
    }
    // A sharing violation must never look like a missing policy.
    let _locked = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(tmp.path().join("locked"))
        .unwrap();
    assert!(matches!(
        super::windows::nt_open_relative(Some(&tmp_handle), std::ffi::OsStr::new("locked"), false),
        Err(ManagedPolicyError::Unreadable(_))
    ));
    let junc_handle =
        super::windows::nt_open_relative(Some(&tmp_handle), std::ffi::OsStr::new("junc_dir"), true)
            .expect("nt_open_relative junction")
            .expect("junction handle");
    assert!(matches!(
        super::windows::verify_dir_handle_security(
            &junc_handle,
            super::windows_acl::DIR_WRITE_MASK
        ),
        Err(ManagedPolicyError::UnsafeFileType(_))
    ));
    // Volume GUID root check rejects SUBST subpaths, UNC shares, empty GUIDs and real non-root dirs.
    assert!(super::windows::is_volume_guid_root(
        r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\"
    ));
    assert!(!super::windows::is_volume_guid_root(
        r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\Users\me"
    ));
    assert!(!super::windows::is_volume_guid_root(
        r"\\?\UNC\server\share\"
    ));
    assert!(!super::windows::is_volume_guid_root(r"\\?\Volume{}\"));
    assert!(matches!(
        super::windows::verify_local_volume_root_handle(&tmp_handle),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    let _ = std::fs::remove_dir(&junc_link);

    // Read-only ACE covering READ_CONTROL | SYNCHRONIZE | FILE_READ_DATA is accepted.
    assert!(super::windows_acl::check_write_ace_trust(
        READ_CONTROL | SYNCHRONIZE | FILE_READ_DATA,
        "S-1-5-32-545",
        super::windows_acl::DIR_WRITE_MASK
    )
    .is_ok());
    // Relaxed-mask boundaries: ROOT_SHARED_MASK allows FILE_APPEND_DATA but rejects FILE_WRITE_ATTRIBUTES;
    // PROGRAM_DATA_MASK allows FILE_WRITE_DATA but rejects FILE_DELETE_CHILD; UNC paths are rejected.
    assert!(super::windows_acl::check_write_ace_trust(
        windows_sys::Win32::Storage::FileSystem::FILE_APPEND_DATA,
        "S-1-5-32-545",
        super::windows_acl::ROOT_SHARED_MASK
    )
    .is_ok());
    assert!(matches!(
        super::windows_acl::check_write_ace_trust(
            windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES,
            "S-1-5-32-545",
            super::windows_acl::ROOT_SHARED_MASK
        ),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    assert!(super::windows_acl::check_write_ace_trust(
        windows_sys::Win32::Storage::FileSystem::FILE_WRITE_DATA,
        "S-1-5-32-545",
        super::windows_acl::PROGRAM_DATA_MASK
    )
    .is_ok());
    assert!(matches!(
        super::windows_acl::check_write_ace_trust(
            FILE_DELETE_CHILD,
            "S-1-5-32-545",
            super::windows_acl::PROGRAM_DATA_MASK
        ),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    assert!(matches!(
        SystemPolicyFs.verify_and_read(Path::new(r"\\server\share\policy.json"), MAX_POLICY_BYTES),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    // Trusted absence under real authoritative ProgramData exercises 128-bit FileIdInfo matching.
    let pd_absent = default_managed_policy_path()
        .expect("default path")
        .parent()
        .expect("parent")
        .with_file_name("ReformedAgentAbsentTestDir")
        .join("policy.json");
    assert_eq!(
        SystemPolicyFs.verify_and_read(&pd_absent, MAX_POLICY_BYTES),
        Ok(None)
    );
    assert!(matches!(
        super::windows_acl::check_write_ace_trust(
            FILE_DELETE_CHILD,
            "S-1-5-32-545",
            super::windows_acl::DIR_WRITE_MASK
        ),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    assert!(matches!(
        super::windows::check_regular_non_reparse(FILE_ATTRIBUTE_REPARSE_POINT, true),
        Err(ManagedPolicyError::UnsafeFileType(_))
    ));
    assert!(matches!(
        super::windows::check_dir_non_reparse(FILE_ATTRIBUTE_REPARSE_POINT, true),
        Err(ManagedPolicyError::UnsafeFileType(_))
    ));
    assert!(matches!(
        super::windows_acl::check_owner_sid(None),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    assert!(matches!(
        super::windows_acl::check_owner_sid(Some("S-1-5-32-545")),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    assert!(super::windows_acl::check_owner_sid(Some(
        "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
    ))
    .is_ok());
    assert!(super::windows_acl::sid_to_string(std::ptr::null_mut()).is_none());
    let mut bogus_sid = [0u8; 8];
    assert!(super::windows_acl::sid_to_string(bogus_sid.as_mut_ptr().cast()).is_none());
    assert!(matches!(
        super::windows_acl::verify_owner_and_dacl(
            std::ptr::null_mut(),
            super::windows_acl::FILE_WRITE_MASK
        ),
        Err(ManagedPolicyError::Unreadable(_))
    ));

    // Real 12-byte SID for Everyone (S-1-1-0): Revision=1, SubAuthCount=1, Auth=1, SubAuth=0.
    let sid_everyone: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    let build_ace = |ace_type: u8, flags: u8, mask: u32, sid: &[u8]| -> Vec<u8> {
        let size = (8 + sid.len()) as u16;
        let mut buf = Vec::with_capacity(size as usize);
        buf.extend_from_slice(&[ace_type, flags]);
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&mask.to_le_bytes());
        buf.extend_from_slice(sid);
        buf
    };

    // Valid 20-byte ACCESS_DENIED_ACE is accepted; header-only 4-byte deny ACE is rejected.
    for (kind, sid) in [
        (ACCESS_ALLOWED_ACE_TYPE, &[][..]),
        (ACCESS_ALLOWED_ACE_TYPE, &sid_everyone[..4]),
        (ACCESS_DENIED_ACE_TYPE, &sid_everyone[..4]),
    ] {
        let mut short = build_ace(kind as u8, 0, FILE_DELETE_CHILD, sid);
        assert!(matches!(
            super::windows_acl::check_ace_ptr(
                short.as_mut_ptr().cast(),
                super::windows_acl::FILE_WRITE_MASK
            ),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));
    }
    let mut valid_deny = build_ace(
        ACCESS_DENIED_ACE_TYPE as u8,
        0,
        FILE_DELETE_CHILD,
        &sid_everyone,
    );
    assert!(super::windows_acl::check_ace_ptr(
        valid_deny.as_mut_ptr().cast(),
        super::windows_acl::FILE_WRITE_MASK
    )
    .is_ok());
    let mut header_only_deny = [ACCESS_DENIED_ACE_TYPE as u8, 0, 4, 0];
    assert!(matches!(
        super::windows_acl::check_ace_ptr(
            header_only_deny.as_mut_ptr().cast(),
            super::windows_acl::FILE_WRITE_MASK
        ),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    let mut malformed_hdr = [ACCESS_DENIED_ACE_TYPE as u8, 0, 2, 0];
    assert!(matches!(
        super::windows_acl::check_ace_ptr(
            malformed_hdr.as_mut_ptr().cast(),
            super::windows_acl::FILE_WRITE_MASK
        ),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));

    // Truncated variable-length SID (claims SubAuthorityCount=2 -> 16 bytes, but buffer only has 12) rejected.
    let mut truncated_sid_ace = build_ace(
        ACCESS_ALLOWED_ACE_TYPE as u8,
        0,
        FILE_READ_DATA,
        &[1, 2, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0],
    );
    assert!(matches!(
        super::windows_acl::check_ace_ptr(
            truncated_sid_ace.as_mut_ptr().cast(),
            super::windows_acl::FILE_WRITE_MASK
        ),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));

    // Unsupported callback allow ACE rejected.
    let mut callback_allow = build_ace(
        ACCESS_ALLOWED_CALLBACK_ACE_TYPE as u8,
        0,
        FILE_READ_DATA,
        &sid_everyone,
    );
    assert!(matches!(
        super::windows_acl::check_ace_ptr(
            callback_allow.as_mut_ptr().cast(),
            super::windows_acl::FILE_WRITE_MASK
        ),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));

    // Inherit-only allow ACE requires a valid bounded SID; malformed SID on inherit-only is rejected.
    let mut inherit_only_valid = build_ace(
        ACCESS_ALLOWED_ACE_TYPE as u8,
        0x08,
        FILE_DELETE_CHILD,
        &sid_everyone,
    );
    assert!(super::windows_acl::check_ace_ptr(
        inherit_only_valid.as_mut_ptr().cast(),
        super::windows_acl::DIR_WRITE_MASK
    )
    .is_ok());
    let mut inherit_only_bad_sid = build_ace(
        ACCESS_ALLOWED_ACE_TYPE as u8,
        0x08,
        FILE_READ_DATA,
        &[9, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0],
    );
    assert!(matches!(
        super::windows_acl::check_ace_ptr(
            inherit_only_bad_sid.as_mut_ptr().cast(),
            super::windows_acl::DIR_WRITE_MASK
        ),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
}

#[test]
fn system_fs_unix_openat_and_schema_expecting_paths() {
    #[cfg(unix)]
    {
        #[cfg(target_os = "macos")]
        const TRUSTED_ETC: &str = "/private/etc";
        #[cfg(not(target_os = "macos"))]
        const TRUSTED_ETC: &str = "/etc";

        // Darwin ACL iteration & tag classifiers: EINVAL/0 end-of-list tolerated, other errors & allow rejected.
        assert_eq!(super::unix::classify_macos_acl_step(0, 0, "dir"), Ok(true));
        assert_eq!(
            super::unix::classify_macos_acl_step(-1, libc::EINVAL, "dir"),
            Ok(false)
        );
        assert_eq!(
            super::unix::classify_macos_acl_step(-1, 0, "dir"),
            Ok(false)
        );
        assert!(matches!(
            super::unix::classify_macos_acl_step(-1, libc::EACCES, "dir"),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));
        assert!(matches!(
            super::unix::classify_macos_acl_step(1, 0, "dir"),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));
        assert!(
            super::unix::check_macos_acl_tag(0, super::unix::MACOS_ACL_EXTENDED_DENY, "dir")
                .is_ok()
        );
        assert!(matches!(
            super::unix::check_macos_acl_tag(-1, super::unix::MACOS_ACL_EXTENDED_DENY, "dir"),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));
        assert!(matches!(
            super::unix::check_macos_acl_tag(0, super::unix::MACOS_ACL_EXTENDED_ALLOW, "dir"),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));
        assert!(matches!(
            super::unix::check_macos_acl_tag(0, 99, "dir"),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));

        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;

            assert!(matches!(
                super::unix::check_platform_acl_fd(-1, "invalid descriptor"),
                Err(ManagedPolicyError::UntrustedLocation(_))
            ));
            assert!(matches!(
                SystemPolicyFs.verify_and_read(Path::new("/etc/hosts"), MAX_POLICY_BYTES),
                Err(ManagedPolicyError::UnsafeFileType(_))
            ));
            assert_eq!(
                SystemPolicyFs.verify_and_read(
                    Path::new("/Library/Application Support/ReformedAgent/nonexistent-policy.json"),
                    MAX_POLICY_BYTES
                ),
                Ok(None)
            );

            // Native Darwin ACL checks against real kernel-backed ACLs via /bin/chmod +a.
            let clean = tempfile::NamedTempFile::new().expect("clean tempfile");
            assert!(
                super::unix::check_platform_acl_fd(clean.as_file().as_raw_fd(), "clean").is_ok()
            );

            let deny_only = tempfile::NamedTempFile::new().expect("deny tempfile");
            let st_deny = std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone deny delete"])
                .arg(deny_only.path())
                .status()
                .expect("chmod +a deny");
            assert!(st_deny.success());
            let f_deny = std::fs::File::open(deny_only.path()).expect("open deny file");
            assert!(super::unix::check_platform_acl_fd(f_deny.as_raw_fd(), "deny").is_ok());

            let allow_only = tempfile::NamedTempFile::new().expect("allow tempfile");
            let st_allow = std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow read"])
                .arg(allow_only.path())
                .status()
                .expect("chmod +a allow");
            assert!(st_allow.success());
            let f_allow = std::fs::File::open(allow_only.path()).expect("open allow file");
            assert!(matches!(
                super::unix::check_platform_acl_fd(f_allow.as_raw_fd(), "allow"),
                Err(ManagedPolicyError::UntrustedLocation(_))
            ));

            let mixed = tempfile::NamedTempFile::new().expect("mixed tempfile");
            assert!(std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone deny delete"])
                .arg(mixed.path())
                .status()
                .expect("chmod deny")
                .success());
            assert!(std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow write"])
                .arg(mixed.path())
                .status()
                .expect("chmod allow")
                .success());
            let f_mixed = std::fs::File::open(mixed.path()).expect("open mixed file");
            assert!(matches!(
                super::unix::check_platform_acl_fd(f_mixed.as_raw_fd(), "mixed"),
                Err(ManagedPolicyError::UntrustedLocation(_))
            ));
        }

        assert!(matches!(
            SystemPolicyFs.verify_and_read(Path::new("/"), MAX_POLICY_BYTES),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));
        assert_eq!(
            SystemPolicyFs.verify_and_read(
                &Path::new(TRUSTED_ETC).join("reformed-agent-nonexistent-test-dir/policy.json"),
                MAX_POLICY_BYTES
            ),
            Ok(None)
        );
        assert_eq!(
            SystemPolicyFs.verify_and_read(
                &Path::new(TRUSTED_ETC).join("reformed-agent-nonexistent-policy.json"),
                MAX_POLICY_BYTES
            ),
            Ok(None)
        );
        assert!(matches!(
            SystemPolicyFs.verify_and_read(
                &Path::new(TRUSTED_ETC).join("../etc/policy.json"),
                MAX_POLICY_BYTES
            ),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));
        assert!(matches!(
            SystemPolicyFs.verify_and_read(
                &Path::new(TRUSTED_ETC).join("bad\0dir/policy.json"),
                MAX_POLICY_BYTES
            ),
            Err(ManagedPolicyError::Unreadable(_))
        ));
        assert!(matches!(
            SystemPolicyFs.verify_and_read(
                &Path::new(TRUSTED_ETC).join("hosts/policy.json"),
                MAX_POLICY_BYTES
            ),
            Err(ManagedPolicyError::UnsafeFileType(_))
        ));
        assert!(SystemPolicyFs
            .verify_and_read(&Path::new(TRUSTED_ETC).join("hosts"), MAX_POLICY_BYTES)
            .expect("read trusted hosts")
            .is_some());
        assert!(matches!(
            SystemPolicyFs.verify_and_read(&Path::new(TRUSTED_ETC).join("hosts"), 1),
            Err(ManagedPolicyError::TooLarge { .. })
        ));
        assert!(matches!(
            SystemPolicyFs.verify_and_read(Path::new(TRUSTED_ETC), MAX_POLICY_BYTES),
            Err(ManagedPolicyError::UnsafeFileType(_))
        ));
        if std::fs::symlink_metadata("/etc/mtab").is_ok_and(|m| m.file_type().is_symlink()) {
            assert!(matches!(
                SystemPolicyFs.verify_and_read(Path::new("/etc/mtab"), MAX_POLICY_BYTES),
                Err(ManagedPolicyError::UnsafeFileType(_))
            ));
        }
    }
    assert!(
        <super::schema::NoDupJson as serde::Deserialize>::deserialize(
            serde::de::value::BytesDeserializer::<serde::de::value::Error>::new(b"x")
        )
        .is_err()
    );
}
