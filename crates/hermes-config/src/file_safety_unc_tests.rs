//! Windows UNC, NT namespace and loopback share boundary tests for `file_safety`.

use super::*;

struct EnvRestore {
    computername: Option<std::ffi::OsString>,
    userdnsdomain: Option<std::ffi::OsString>,
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match self.computername.take() {
            Some(v) => std::env::set_var("COMPUTERNAME", v),
            None => std::env::remove_var("COMPUTERNAME"),
        }
        match self.userdnsdomain.take() {
            Some(v) => std::env::set_var("USERDNSDOMAIN", v),
            None => std::env::remove_var("USERDNSDOMAIN"),
        }
    }
}

fn with_unc_env(computername: Option<&str>, userdnsdomain: Option<&str>, run: impl FnOnce()) {
    let _lock = crate::managed_gateway::test_lock::lock();
    let _restore = EnvRestore {
        computername: std::env::var_os("COMPUTERNAME"),
        userdnsdomain: std::env::var_os("USERDNSDOMAIN"),
    };
    match computername {
        Some(v) => std::env::set_var("COMPUTERNAME", v),
        None => std::env::remove_var("COMPUTERNAME"),
    }
    match userdnsdomain {
        Some(v) => std::env::set_var("USERDNSDOMAIN", v),
        None => std::env::remove_var("USERDNSDOMAIN"),
    }
    run();
}

#[test]
fn refuses_nt_namespace_prefixes_and_keeps_the_local_long_form() {
    let fx = fixture();
    for raw in [
        r"\??\C:\notes.md",
        r"\\.\PhysicalDrive0",
        "//./pipe/fixture",
        r"\\?\UNC\fixture-host\share\notes.md",
        r"\\?\unc\fixture-host\share\notes.md",
        r"\\?\GLOBALROOT\Device\HarddiskVolume1\notes.md",
        r"\Device\Mup\attacker\share\file",
        r"\device\mup\attacker\share\file",
        r"/Device/HarddiskVolume1/Users/me/auth.json",
        r"\GLOBAL??\C:\notes.md",
        r"\global??\UNC\attacker\share\file",
        r"\\?\C:",
        r"//?/C:",
        r"\\?\C:notes.md",
    ] {
        let error = blocked(&fx, Path::new(raw));
        assert!(error.contains("NT or device namespace"), "{raw}: {error}");
    }
    allowed(&fx, Path::new(r"\\?\C:\fixture\notes.md"));
    allowed(&fx, Path::new(r"//?/c:/fixture/notes.md"));
}

#[test]
fn refuses_every_long_path_prefix_but_a_drive() {
    let fx = fixture();
    for raw in [
        r"\\?\GLOBAL\UNC\fixture-host\share\notes.md",
        r"\\?\global\unc\fixture-host\share\notes.md",
        r"\\?\PIPE\fixture",
        r"\\?\Volume{00000000-0000-0000-0000-000000000000}\notes.md",
        "//?/GLOBAL/UNC/fixture-host/share/notes.md",
    ] {
        let error = blocked(&fx, Path::new(raw));
        assert!(error.contains("NT or device namespace"), "{raw}: {error}");
    }
    allowed(&fx, Path::new(r"\\?\c:\fixture\notes.md"));
}

#[test]
fn reads_a_loopback_admin_share_as_its_drive_path() {
    for (raw, expected) in [
        (
            r"\\localhost\C$\Users\me\auth.json",
            r"C:\Users\me\auth.json",
        ),
        (
            r"\\127.0.0.1\c$\Users\me\auth.json",
            r"c:\Users\me\auth.json",
        ),
        ("//[::1]/D$/me/auth.json", r"D:\me\auth.json"),
    ] {
        let local = local_drive_spelling(raw, true);
        assert_eq!(local, PathBuf::from(expected), "{raw}");
    }
    assert_eq!(
        local_drive_spelling(r"\\localhost\C$", true),
        PathBuf::from(r"C:\")
    );
    for raw in [
        r"\\fileserver\C$\notes.md",
        r"\\localhost\share\notes.md",
        r"\\localhost\1$\notes.md",
    ] {
        assert_eq!(local_drive_spelling(raw, true), PathBuf::from(raw), "{raw}");
    }
    let raw = r"\\localhost\C$\notes.md";
    assert_eq!(local_drive_spelling(raw, false), PathBuf::from(raw));
}

#[cfg(windows)]
#[test]
fn refuses_a_credential_store_named_through_a_loopback_admin_share() {
    let fx = fixture();
    let auth = touch(&fx.home.join("auth.json")).to_path_buf();
    let plain = std::fs::canonicalize(&auth).expect("canonical");
    let plain = plain.to_string_lossy();
    let plain = plain.strip_prefix(r"\\?\").unwrap_or(&plain);
    let (drive, rest) = plain.split_once(':').expect("drive path");
    let share = format!(r"\\localhost\{drive}${rest}");
    assert!(blocked(&fx, Path::new(&share)).contains("credential store"));
}

#[test]
fn reads_an_admin_share_on_this_computers_full_name_as_its_drive_path() {
    with_unc_env(Some("FIXTURE-PC"), None, || {
        assert_eq!(
            local_drive_spelling(r"\\fixture-pc.corp.example\C$\me\auth.json", true),
            PathBuf::from(r"C:\me\auth.json")
        );
        assert_eq!(
            local_drive_spelling(r"\\fixture-pc2.corp.example\C$\me\auth.json", true),
            PathBuf::from(r"\\fixture-pc2.corp.example\C$\me\auth.json")
        );
    });
}

#[test]
fn refuses_computername_subdomain_spoofs_and_allows_exact_domain_and_loopback() {
    let fx = fixture();
    let guard = ReadSafetyGuard::for_home(&fx.home, true, true);
    with_unc_env(Some("FIXTURE-PC"), Some("corp.example"), || {
        for blocked_unc in [
            r"\\fixture-pc.attacker.com\share\file",
            r"\\fixture-pc.attacker.com\C$\public.txt",
            r"\\fixture-pc.corp.example.attacker.com\C$\public.txt",
            r"\\fixture-pc.\C$\public.txt",
            "//fixture-pc.attacker.com/C$/public.txt",
        ] {
            let err = guard
                .read_block_error(Path::new(blocked_unc))
                .unwrap_or_else(|| panic!("{blocked_unc} must be blocked"));
            assert!(
                err.contains("NT or device namespace"),
                "{blocked_unc}: {err}"
            );
            assert!(guard.is_resolved_entry_blocked(Path::new(blocked_unc), false));
        }

        for allowed_unc in [
            r"\\127.0.0.1\C$\public.txt",
            r"\\0--1.ipv6-literal.net\C$\public.txt",
            r"\\fixture-pc\C$\public.txt",
            r"\\fixture-pc.corp.example\C$\public.txt",
            r"\\fixture-pc.corp.example.\C$\public.txt",
        ] {
            assert_eq!(
                guard.read_block_error(Path::new(allowed_unc)),
                None,
                "{allowed_unc}"
            );
        }
        assert!(!guard.is_resolved_entry_blocked(
            Path::new(r"\\fixture-pc.corp.example\C$\public.txt"),
            false
        ));

        let win_guard = ReadSafetyGuard {
            windows: true,
            fold_case: true,
            hub_bases: vec![],
            credential_bases: vec![r"c:\users\me\auth.json".into()],
            incomplete_profiles_error: None,
        };
        for admin in [
            r"\\127.0.0.1\C$\Users\me\auth.json",
            r"\\fixture-pc.corp.example\C$\Users\me\auth.json",
        ] {
            assert!(win_guard.is_resolved_entry_blocked(Path::new(admin), false));
        }
        assert_eq!(
            local_drive_spelling(r"\\127.0.0.1\C$\project\.env", true),
            PathBuf::from(r"C:\project\.env")
        );
        assert_eq!(
            local_drive_spelling(r"\\fixture-pc.corp.example\C$\project\.env", true),
            PathBuf::from(r"C:\project\.env")
        );
        #[cfg(windows)]
        {
            let auth = touch(&fx.home.join("auth.json")).to_path_buf();
            let canonical = std::fs::canonicalize(&auth).expect("canonical auth");
            let plain = canonical.to_string_lossy();
            let plain = plain.strip_prefix(r"\\?\").unwrap_or(&plain);
            let (drive, rest) = plain.split_once(':').expect("drive path");
            for admin in [
                format!(r"\\127.0.0.1\{drive}${rest}"),
                format!(r"\\fixture-pc.corp.example\{drive}${rest}"),
                r"\\127.0.0.1\C$\project\.env".to_string(),
                r"\\fixture-pc.corp.example\C$\project\.env".to_string(),
            ] {
                let err = guard
                    .read_block_error(Path::new(&admin))
                    .unwrap_or_else(|| panic!("{admin} must be blocked"));
                assert!(!err.contains("NT or device namespace"), "{admin}: {err}");
            }
        }
    });

    with_unc_env(Some("FIXTURE-PC"), None, || {
        assert_eq!(
            guard.read_block_error(Path::new(r"\\fixture-pc\C$\public.txt")),
            None
        );
        for spoofs in [
            r"\\fixture-pc.corp.example\C$\public.txt",
            r"\\fixture-pc.attacker.com\C$\public.txt",
        ] {
            let err = guard.read_block_error(Path::new(spoofs)).expect("blocked");
            assert!(err.contains("NT or device namespace"), "{spoofs}: {err}");
        }
    });

    with_unc_env(None, Some("corp.example"), || {
        for raw in [
            r"\\fixture-pc\C$\public.txt",
            r"\\fixture-pc.corp.example\C$\public.txt",
        ] {
            let err = guard.read_block_error(Path::new(raw)).expect("blocked");
            assert!(err.contains("NT or device namespace"), "{raw}: {err}");
        }
    });
}

#[test]
fn refuses_loopback_unc_canonical_entries_and_remote_unc_paths() {
    let fx = fixture();
    let guard = ReadSafetyGuard {
        windows: true,
        fold_case: true,
        hub_bases: vec![r"c:\home\.hermes\skills\.hub".into()],
        credential_bases: vec![r"c:\home\.hermes\auth.json".into()],
        incomplete_profiles_error: None,
    };
    assert!(
        guard.is_resolved_entry_blocked(Path::new(r"\\localhost\C$\home\.hermes\auth.json"), false)
    );
    assert!(guard.is_resolved_entry_blocked(
        Path::new(r"\\?\UNC\localhost\C$\home\.hermes\auth.json"),
        false
    ));
    assert!(guard.is_resolved_entry_blocked(
        Path::new(r"\\?\UNC\127.0.0.1\C$\home\.hermes\skills\.hub\index.json"),
        false
    ));
    assert!(
        !guard.is_resolved_entry_blocked(Path::new(r"\\localhost\C$\home\.hermes\SOUL.md"), false)
    );
    assert!(!guard.is_resolved_entry_blocked(Path::new(r"\\?\C:\home\.hermes\SOUL.md"), false));
    assert!(guard.is_resolved_entry_blocked(
        Path::new(r"\\?\UNC\localhost\C$\home\.hermes\SOUL.md"),
        false
    ));
    assert!(
        !guard.is_resolved_entry_blocked(Path::new(r"c:\home\.hermes\skills\.hub-other"), false)
    );

    let unix_guard = ReadSafetyGuard {
        windows: false,
        fold_case: false,
        hub_bases: vec![],
        credential_bases: vec!["/home/.hermes/vault".into()],
        incomplete_profiles_error: None,
    };
    assert!(
        unix_guard.is_resolved_entry_blocked(Path::new("/home/.hermes/vault/secret.txt"), false)
    );
    assert!(!unix_guard.is_resolved_entry_blocked(Path::new("/home/.hermes/vault-notes.md"), false));

    for raw in [
        r"\\?\UNC\attacker\share\file",
        r"\\.\PhysicalDrive0",
        r"\\attacker\share\file",
        r"\Device\Mup\attacker\share\file",
        r"\GLOBAL??\C:\notes.md",
    ] {
        assert_eq!(resolve_path_chain(Path::new(raw)), vec![PathBuf::from(raw)]);
    }
    for raw in [r"\\attacker\share\file", "//attacker/share/file"] {
        let err = read_block_error_in(Path::new(raw), &fx.home, true, true)
            .expect("remote UNC must be blocked");
        assert!(err.contains("NT or device namespace"), "{raw}: {err}");
    }
}

#[test]
fn canonical_local_io_path_maps_loopback_shares_only_on_windows() {
    let loopback = Path::new(r"\\localhost\C$\outside\notes.txt");
    let ip_loopback = Path::new(r"\\127.0.0.1\D$\public\readme.md");
    let verbatim_drive = Path::new(r"\\?\C:\fixture\notes.md");
    let remote = Path::new(r"\\attacker\share\file");
    let unix_path = Path::new("/tmp/notes.txt");

    if cfg!(windows) {
        assert_eq!(
            canonical_local_io_path(loopback),
            PathBuf::from(r"C:\outside\notes.txt")
        );
        assert_eq!(
            canonical_local_io_path(ip_loopback),
            PathBuf::from(r"D:\public\readme.md")
        );
    } else {
        assert_eq!(canonical_local_io_path(loopback), loopback);
        assert_eq!(canonical_local_io_path(ip_loopback), ip_loopback);
    }
    assert_eq!(canonical_local_io_path(verbatim_drive), verbatim_drive);
    assert_eq!(canonical_local_io_path(remote), remote);
    assert_eq!(canonical_local_io_path(unix_path), unix_path);
}
