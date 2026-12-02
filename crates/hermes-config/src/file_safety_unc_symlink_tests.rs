//! Windows UNC/NT symlink, junction and canonicalization stop-boundary tests for `file_safety`.

use super::*;

#[cfg(unix)]
#[test]
fn refuses_symlinks_targeting_nt_namespace_and_remote_unc_without_resolving() {
    let fx = fixture();
    let outside = std::fs::canonicalize(&fx.outside).expect("canonical outside");
    for (name, target) in [
        ("unc-link", r"\\?\UNC\attacker\share\file"),
        ("dev-link", r"\\.\PhysicalDrive0"),
        ("smb-link", r"\\attacker\share\file"),
        ("mup-link", r"\Device\Mup\attacker\share\file"),
        ("vol-link", r"\Device\HarddiskVolume1\Users\me\auth.json"),
        ("global-link", r"\GLOBAL??\C:\notes.md"),
        ("bare-drive-link", r"\\?\C:"),
    ] {
        let link = fx.outside.join(name);
        std::os::unix::fs::symlink(target, &link).expect("symlink");
        assert_eq!(
            resolve_path_chain(&link),
            vec![outside.join(name), PathBuf::from(target)]
        );
        let err = blocked(&fx, &link);
        assert!(err.contains("NT or device namespace"), "{name}: {err}");
    }

    for (name, target) in [
        ("unc-dir-link", r"\\?\UNC\attacker\share"),
        ("mup-dir-link", r"\Device\Mup\attacker\share"),
        ("bare-drive-dir-link", r"\\?\C:"),
    ] {
        let dir_link = fx.outside.join(name);
        std::os::unix::fs::symlink(target, &dir_link).expect("dir symlink");
        for probe in [
            dir_link.join("secret.txt"),
            dir_link.join("..").join("public.txt"),
        ] {
            let err = blocked(&fx, &probe);
            assert!(err.contains("NT or device namespace"), "{name}: {err}");
        }
    }

    let fwd_link = fx.outside.join("fwd-unc-link");
    std::os::unix::fs::symlink("//attacker/share/file", &fwd_link).expect("fwd unc symlink");
    let win_err = read_block_error_in(&fwd_link, &fx.home, true, true).expect("windows UNC");
    assert!(win_err.contains("NT or device namespace"), "{win_err}");
    assert_eq!(read_block_error_in(&fwd_link, &fx.home, false, true), None);
}

#[cfg(windows)]
fn loopback_share_parts(path: &Path) -> (String, String, String) {
    let canonical = std::fs::canonicalize(path).expect("canonical path");
    let plain = canonical.to_string_lossy();
    let plain = plain.strip_prefix(r"\\?\").unwrap_or(&plain);
    let (drive, rest) = plain.split_once(':').expect("drive path");
    (
        format!(r"\\localhost\{drive}${rest}"),
        format!(r"\\127.0.0.1\{drive}${rest}"),
        format!(r"\\?\UNC\localhost\{drive}${rest}"),
    )
}

#[cfg(windows)]
#[test]
fn refuses_loopback_admin_share_homes_canonical_unc_entries_and_junctions() {
    let fx = fixture();
    let canonical_home = std::fs::canonicalize(&fx.home).expect("canonical home");
    touch(&fx.home.join("auth.json"));
    touch(&fx.home.join("skills").join(".hub").join("index.json"));
    touch(&fx.home.join("SOUL.md"));
    let (share_home, ip_home, verbatim_unc_home) = loopback_share_parts(&fx.home);

    assert!(
        blocked(&fx, &PathBuf::from(&share_home).join("auth.json")).contains("credential store")
    );
    assert!(blocked(&fx, &PathBuf::from(&ip_home).join("auth.json")).contains("credential store"));
    assert!(blocked(
        &fx,
        &PathBuf::from(&share_home)
            .join("skills")
            .join(".hub")
            .join("index.json")
    )
    .contains("skills hub cache"));
    assert!(blocked(&fx, Path::new(&verbatim_unc_home)).contains("NT or device namespace"));
    assert!(
        blocked(&fx, &PathBuf::from(&verbatim_unc_home).join("skills"))
            .contains("NT or device namespace")
    );

    let share_guard = ReadSafetyGuard::for_home(Path::new(&share_home), true, true);
    assert!(share_guard.is_resolved_entry_blocked(&canonical_home.join("auth.json"), false));
    assert!(share_guard.is_resolved_entry_blocked(
        &canonical_home
            .join("skills")
            .join(".hub")
            .join("index.json"),
        false
    ));

    let local_guard = ReadSafetyGuard::for_home(&fx.home, true, true);
    assert!(local_guard
        .is_resolved_entry_blocked(&PathBuf::from(&verbatim_unc_home).join("auth.json"), false));
    assert!(local_guard.is_resolved_entry_blocked(
        &PathBuf::from(&verbatim_unc_home)
            .join("skills")
            .join(".hub")
            .join("index.json"),
        false
    ));

    let junc = fx.outside.join("home-junction");
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junc)
        .arg(&fx.home)
        .stdout(std::process::Stdio::null())
        .status()
        .expect("mklink /J");
    assert!(made.success(), "mklink /J");
    assert!(blocked(&fx, &junc.join("auth.json")).contains("credential store"));
    assert!(
        blocked(&fx, &junc.join("skills").join(".hub").join("index.json"))
            .contains("skills hub cache")
    );
}

#[cfg(windows)]
#[test]
fn refuses_windows_symlinks_to_nt_namespace_unc_and_loopback_shares() {
    let fx = fixture();
    touch(&fx.home.join("auth.json"));
    touch(&fx.home.join("skills").join(".hub").join("index.json"));
    let (share_home, _, _) = loopback_share_parts(&fx.home);

    let unc_link = fx.outside.join("unc-link");
    if let Err(err) = std::os::windows::fs::symlink_file(r"\\?\UNC\attacker\share\file", &unc_link)
    {
        assert!(std::env::var_os("CI").is_none(), "symlink_file: {err}");
        return;
    }
    for (name, target) in [
        ("dev-link", r"\\.\PhysicalDrive0"),
        ("mup-link", r"\Device\Mup\attacker\share\file"),
        ("global-link", r"\GLOBAL??\C:\notes.md"),
        ("bare-drive-link", r"\\?\C:"),
    ] {
        let link = fx.outside.join(name);
        std::os::windows::fs::symlink_file(target, &link).expect("nt symlink");
        assert!(
            blocked(&fx, &link).contains("NT or device namespace"),
            "{name}"
        );
        if target == r"\\?\C:" {
            assert!(
                blocked(&fx, &link.join("public.txt")).contains("NT or device namespace"),
                "{name}/public.txt"
            );
        }
    }
    let bare_dir_link = fx.outside.join("bare-drive-dir-link");
    std::os::windows::fs::symlink_dir(r"\\?\C:", &bare_dir_link).expect("bare drive dir symlink");
    assert!(blocked(&fx, &bare_dir_link.join("public.txt")).contains("NT or device namespace"));
    let loop_auth_link = fx.outside.join("loop-auth-link");
    std::os::windows::fs::symlink_file(format!(r"{share_home}\auth.json"), &loop_auth_link)
        .expect("loop auth symlink");
    let loop_hub_link = fx.outside.join("loop-hub-link");
    std::os::windows::fs::symlink_file(
        format!(r"{share_home}\skills\.hub\index.json"),
        &loop_hub_link,
    )
    .expect("loop hub symlink");
    let loop_home_link = fx.outside.join("loop-home-link");
    std::os::windows::fs::symlink_dir(&share_home, &loop_home_link).expect("loop home dir symlink");

    assert!(blocked(&fx, &unc_link).contains("NT or device namespace"));
    for blocked_unc_link in [
        loop_auth_link,
        loop_hub_link,
        loop_home_link.join("auth.json"),
        loop_home_link
            .join("skills")
            .join(".hub")
            .join("index.json"),
        loop_home_link.join("skills"),
    ] {
        assert!(
            blocked(&fx, &blocked_unc_link).contains("NT or device namespace"),
            "{}",
            blocked_unc_link.display()
        );
    }

    let (unc_chain, unc_limit) =
        resolve_path_chain_for(Path::new(&format!(r"{share_home}\auth.json")), true);
    assert!(!unc_limit);
    let stopped = unc_chain.last().expect("stopped unc hop");
    assert!(
        is_nt_namespace_or_remote_unc(&stopped.to_string_lossy(), true),
        "{}",
        stopped.display()
    );
    assert!(
        !stopped.to_string_lossy().ends_with("auth.json"),
        "must stop at first canonical \\\\?\\UNC component: {}",
        stopped.display()
    );

    let drive_auth_link = fx.outside.join("drive-auth-link");
    std::os::windows::fs::symlink_file(fx.home.join("auth.json"), &drive_auth_link)
        .expect("drive auth symlink");
    let drive_hub_link = fx.outside.join("drive-hub-link");
    std::os::windows::fs::symlink_file(
        fx.home.join("skills").join(".hub").join("index.json"),
        &drive_hub_link,
    )
    .expect("drive hub symlink");
    assert!(blocked(&fx, &drive_auth_link).contains("credential store"));
    assert!(blocked(&fx, &drive_hub_link).contains("skills hub cache"));
}

#[test]
fn canonicalize_forbidden_unc_stops_before_probing_remaining_components() {
    let mut read_link_probes = Vec::new();
    let mut canonicalize_probes = Vec::new();
    let input = PathBuf::from("//localhost/C$/mount/secret/auth.json");
    let (chain, hit_limit) = resolve_chain_with(
        input,
        true,
        &mut |path| {
            read_link_probes.push(path.to_path_buf());
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "not a link",
            ))
        },
        &mut |path| {
            canonicalize_probes.push(path.to_path_buf());
            let text = path.to_string_lossy();
            assert!(
                !text.contains("secret") && !text.contains("auth.json"),
                "probed component after canonical \\\\?\\UNC: {text}"
            );
            if text.ends_with("mount") {
                Ok(PathBuf::from(r"\\?\UNC\localhost\C$\mount"))
            } else {
                Ok(path.to_path_buf())
            }
        },
    );
    assert!(!hit_limit);
    assert_eq!(chain, vec![PathBuf::from(r"\\?\UNC\localhost\C$\mount")]);
    assert!(
        !read_link_probes
            .iter()
            .chain(canonicalize_probes.iter())
            .any(|p| {
                let s = p.to_string_lossy();
                s.contains("secret") || s.contains("auth.json")
            }),
        "probes leaked past forbidden canonical prefix: rl={read_link_probes:?} canon={canonicalize_probes:?}"
    );
}

#[test]
fn step_symlink_halts_bare_nt_drive_prefix_before_attaching_tail() {
    let mut read_link_probes = Vec::new();
    let mut canonicalize_probes = Vec::new();
    let input = PathBuf::from("//localhost/C$/outside/bare-drive-link/public.txt");
    let (chain, hit_limit) = resolve_chain_with(
        input,
        true,
        &mut |path| {
            read_link_probes.push(path.to_path_buf());
            if path.ends_with("bare-drive-link") {
                Ok(PathBuf::from(r"\\?\C:"))
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not a link",
                ))
            }
        },
        &mut |path| {
            canonicalize_probes.push(path.to_path_buf());
            Ok(path.to_path_buf())
        },
    );
    assert!(!hit_limit);
    assert_eq!(
        chain,
        vec![
            PathBuf::from("//localhost/C$/outside/bare-drive-link"),
            PathBuf::from(r"\\?\C:")
        ]
    );
    assert!(
        !read_link_probes
            .iter()
            .chain(canonicalize_probes.iter())
            .any(|p| p.to_string_lossy().contains("public.txt")),
        "bare NT drive target must halt before probing tail: rl={read_link_probes:?} canon={canonicalize_probes:?}"
    );
}
