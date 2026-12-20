use std::collections::HashMap;
use std::path::Path;

use super::mount_guard::{
    cwd_bind_refusal, host_cwd_mount_refusal, host_path_key, inspect_reuse_result,
    parse_volume_spec, requested_volumes_map,
};
use super::mount_guard_tests::{GuardLayout, SavedEnv};

const VALID_ID: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

#[test]
fn s1_inspect_reuse_result_requires_full_64_hex_id_and_valid_mounts() {
    let empty = HashMap::new();
    assert!(inspect_reuse_result(None, &empty).is_err());
    assert!(inspect_reuse_result(Some("[]"), &empty).is_err());
    for bad_id in [
        "",
        "short-name",
        "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
    ] {
        let payload = serde_json::json!({"Id": bad_id, "Mounts": []}).to_string();
        assert!(inspect_reuse_result(Some(&payload), &empty)
            .unwrap_err()
            .contains("container ID"));
    }
    let bad_mounts = serde_json::json!({"Id": VALID_ID, "Mounts": [{}]}).to_string();
    assert!(inspect_reuse_result(Some(&bad_mounts), &empty).is_err());

    let ok = serde_json::json!({"Id": VALID_ID, "Mounts": []}).to_string();
    assert_eq!(inspect_reuse_result(Some(&ok), &empty).unwrap(), VALID_ID);
}

#[test]
fn s2_s3_host_cwd_prefix_and_strict_mount_entry_validation() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();
    let empty = HashMap::new();
    let home_str = layout.home.to_string_lossy().replace('\\', "/");

    let cwd4 = serde_json::json!([
        {"Type": "bind", "Source": home_str, "Destination": "/host-cwd-4", "RW": true}
    ])
    .to_string();
    assert!(cwd_bind_refusal(Some(&cwd4), &empty).is_some());

    assert_eq!(
        cwd_bind_refusal(Some("[{}]"), &empty).as_deref(),
        Some("its mounts could not be read")
    );
    let missing_dest = serde_json::json!([
        {"Type": "bind", "Source": home_str, "RW": true}
    ])
    .to_string();
    assert_eq!(
        cwd_bind_refusal(Some(&missing_dest), &empty).as_deref(),
        Some("its mounts could not be read")
    );
    let rel_dest = serde_json::json!([
        {"Type": "bind", "Source": home_str, "Destination": "workspace", "RW": true}
    ])
    .to_string();
    assert_eq!(
        cwd_bind_refusal(Some(&rel_dest), &empty).as_deref(),
        Some("its mounts could not be read")
    );
    let rel_source = serde_json::json!([
        {"Type": "bind", "Source": "unknown-relative", "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    assert!(cwd_bind_refusal(Some(&rel_source), &empty)
        .unwrap()
        .contains("cannot be mapped"));
}

#[test]
fn drive_letter_bind_sources_require_rooted_separator() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();
    let empty = HashMap::new();

    let rooted = serde_json::json!([
        {"Type": "bind", "Source": "Q:/safe-dir", "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    assert_eq!(cwd_bind_refusal(Some(&rooted), &empty), None);

    let drive_relative = serde_json::json!([
        {"Type": "bind", "Source": "Q:relative", "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    assert!(cwd_bind_refusal(Some(&drive_relative), &empty)
        .unwrap()
        .contains("cannot be mapped"));
}

#[test]
fn s4_s5_named_volumes_and_native_path_identity_never_grant_false_exemption() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();
    let home_str = layout.home.to_string_lossy().replace('\\', "/");

    assert!(parse_volume_spec("home:/workspace").is_none());
    let named_req = requested_volumes_map(&["home:/workspace".to_owned()]);
    assert!(named_req.is_empty());
    let home_bind = serde_json::json!([
        {"Type": "bind", "Source": home_str, "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    assert!(cwd_bind_refusal(Some(&home_bind), &named_req).is_some());

    let lead_space_req = requested_volumes_map(&[format!(" {home_str}:/workspace")]);
    assert!(cwd_bind_refusal(Some(&home_bind), &lead_space_req).is_some());
    #[cfg(unix)]
    {
        let space_req = requested_volumes_map(&[format!("{home_str} :/workspace")]);
        assert!(cwd_bind_refusal(Some(&home_bind), &space_req).is_some());
        assert_ne!(host_path_key("/tmp/a\\b"), host_path_key("/tmp/a/b"));
    }
    #[cfg(windows)]
    {
        assert_ne!(
            host_path_key("Z:/NonexistentCaseDir/Alpha"),
            host_path_key("Z:/NonexistentCaseDir/alpha")
        );
        assert_ne!(
            host_path_key("Z:/NonexistentCaseDir/Alpha "),
            host_path_key("Z:/NonexistentCaseDir/Alpha")
        );
    }
}

#[test]
fn s6_s7_no_guessed_desktop_exemption_and_wsl_drive_refusal() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    let _s6 = SavedEnv::set(&[("HERMES_REAL_HOME", Some(Path::new("/host_mnt/data")))]);
    let req_data = requested_volumes_map(&["/data:/workspace".to_owned()]);
    let host_mnt_bind = serde_json::json!([
        {"Type": "bind", "Source": "/host_mnt/data", "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    let s6_reason = cwd_bind_refusal(Some(&host_mnt_bind), &req_data).unwrap();
    assert!(s6_reason.contains("the home directory"), "{s6_reason}");
    drop(_s6);

    let _s7 = SavedEnv::set(&[("HERMES_REAL_HOME", Some(Path::new("/mnt/q/Users/me")))]);
    let wsl_bind = serde_json::json!([
        {"Type": "bind", "Source": "/run/desktop/mnt/host/q/Users/me", "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    let wsl_root_bind = serde_json::json!([
        {"Type": "bind", "Source": "/run/desktop/mnt/host/q", "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    let wsl_reason = cwd_bind_refusal(Some(&wsl_bind), &HashMap::new()).unwrap();
    assert!(wsl_reason.contains("the home directory"), "{wsl_reason}");
    let wsl_root_reason = cwd_bind_refusal(Some(&wsl_root_bind), &HashMap::new()).unwrap();
    assert!(
        wsl_root_reason.contains("contains a Hermes home") && wsl_root_reason.contains("Users"),
        "{wsl_root_reason}"
    );
}

#[test]
fn s12_s13_parent_relative_keys_stay_distinct_and_uppercase_work_tree_refused() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    // S12 & I4: leading `..` on a guaranteed-missing relative path stays distinct; rooted `/..` stays rooted.
    let missing = "__hermes_missing_rel_s12_check__";
    assert_ne!(
        host_path_key(&format!("../{missing}")),
        host_path_key(missing)
    );
    assert_eq!(
        host_path_key(&format!("../{missing}")),
        Some(format!("../{missing}"))
    );
    assert_eq!(
        host_path_key(&format!("/../{missing}")),
        Some(format!("/{missing}"))
    );
    #[cfg(windows)]
    {
        assert_ne!(
            host_path_key(&format!("Q:../{missing}")),
            host_path_key(&format!("Q:{missing}"))
        );
        assert_eq!(
            host_path_key(&format!("Q:../{missing}")),
            Some(format!("Q:../{missing}"))
        );
        assert_eq!(
            host_path_key(&format!("Q:/../{missing}")),
            Some(format!("Q:/{missing}"))
        );
    }

    // S13: differently-cased work-tree directory names stay refused (never exempted via lowercasing).
    let upper_ws = layout.hermes_root.join("WORKSPACE");
    let reason = host_cwd_mount_refusal(&upper_ws).unwrap();
    assert!(reason.contains("outside its work trees"), "{reason}");
}

#[test]
fn evidence_gap_failed_protected_agent_home_enumeration_fails_closed() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();
    let not_a_dir = layout.root.join("home-file");
    std::fs::write(&not_a_dir, b"not a directory").unwrap();
    let _bad_home = SavedEnv::set(&[("HERMES_REAL_HOME", Some(&not_a_dir))]);

    let reason = host_cwd_mount_refusal(&layout.project).unwrap();
    assert!(reason.contains("could not be enumerated"), "{reason}");
}

#[cfg(unix)]
#[test]
fn s8_s9_and_symlinked_profile_fail_closed_on_unix() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    let alias = layout.root.join("alias");
    symlink(&layout.hermes_root, &alias).unwrap();
    assert!(host_cwd_mount_refusal(&alias.join("missing/../sessions")).is_some());

    let bad_utf8_tree = layout
        .hermes_root
        .join(OsString::from_vec(vec![0xff]))
        .join("workspace");
    assert!(host_cwd_mount_refusal(&bad_utf8_tree).is_some());
    let bad_utf8_under_ws = layout
        .hermes_root
        .join("workspace")
        .join(OsString::from_vec(vec![0xff]));
    assert!(host_cwd_mount_refusal(&bad_utf8_under_ws).is_some());

    let other_home = layout.root.join("other-home");
    std::fs::create_dir_all(&other_home).unwrap();
    let custom_link = layout.root.join("custom-profile-link");
    symlink(&layout.profile, &custom_link).unwrap();
    let _custom = SavedEnv::set(&[
        ("HOME", Some(&other_home)),
        ("HERMES_REAL_HOME", Some(&other_home)),
        ("HERMES_HOME", Some(&custom_link)),
    ]);
    assert!(host_cwd_mount_refusal(&layout.hermes_root.join("profiles/other/sessions")).is_some());
}

#[cfg(unix)]
#[test]
fn s10_non_utf8_unix_cwd_skips_workspace_mount_flags() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    let sibling_fffd = layout.root.join("dir_\u{fffd}");
    let sibling_ff = layout.root.join(OsString::from_vec(b"dir_\xff".to_vec()));
    std::fs::create_dir_all(&sibling_fffd).unwrap();
    std::fs::create_dir_all(&sibling_ff).unwrap();
    let _real = SavedEnv::set(&[("HERMES_REAL_HOME", Some(&sibling_fffd))]);
    let docker = super::DockerBackend::new(
        None,
        Some("ubuntu:22.04".into()),
        true,
        false,
        None,
        None,
        None,
        false,
        None,
        Vec::new(),
        Vec::new(),
        30,
        4096,
    );
    let mut args = Vec::new();
    docker.append_cwd_mount_args_for(&sibling_ff, &mut args);
    assert!(args.is_empty());
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn evidence_gap_mixed_case_aliases_refused_on_case_insensitive_os() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();
    let missing_home = layout.root.join("CaseHome");
    let missing_hermes = layout.root.join("CaseHermes");
    let _case_env = SavedEnv::set(&[
        ("HERMES_REAL_HOME", Some(&missing_home)),
        ("HERMES_HOME", Some(&missing_hermes)),
    ]);

    assert!(host_cwd_mount_refusal(&layout.root.join("CASEHOME")).is_some());
    assert!(host_cwd_mount_refusal(&layout.root.join("CASEHERMES/SESSIONS")).is_some());

    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use std::path::PathBuf;

        let bad_utf16 = OsString::from_wide(&[0xD800]);
        let existing_bad = layout.hermes_root.join("workspace").join(&bad_utf16);
        std::fs::create_dir_all(&existing_bad).unwrap();
        assert!(std::fs::canonicalize(&existing_bad).is_ok());
        let reason = host_cwd_mount_refusal(&existing_bad).unwrap();
        assert!(reason.contains("outside its work trees"), "{reason}");
        assert_eq!(host_cwd_mount_refusal(&layout.root.join(&bad_utf16)), None);

        // S9 verbatim stripping branches (plain path + \\?\UNC\).
        assert_eq!(
            super::mount_guard::strip_verbatim(PathBuf::from(r"C:\plain\dir")),
            PathBuf::from(r"C:\plain\dir")
        );
        assert_eq!(
            super::mount_guard::strip_verbatim(PathBuf::from(r"\\?\UNC\Server\Share\dir")),
            PathBuf::from(r"\\Server\Share\dir")
        );
        assert_eq!(
            super::mount_guard::strip_verbatim(PathBuf::from(r"\\?\Volume{0123}\dir")),
            PathBuf::from(r"\\?\Volume{0123}\dir")
        );
    }
}

#[cfg(windows)]
#[test]
fn s14_windows_prefix_matching_equates_mixed_separator_unc_and_verbatim_prefixes() {
    use super::mount_guard::native_suffix_under;

    assert_eq!(
        native_suffix_under(
            Path::new("//server/share/Users/Alice/sub"),
            Path::new(r"\\SERVER\SHARE\users\alice"),
        ),
        Some(Path::new("sub").to_path_buf())
    );
    assert_eq!(
        native_suffix_under(
            Path::new(r"\\?\UNC\server\share\Users\Alice"),
            Path::new(r"\\SERVER\SHARE\users\alice"),
        ),
        Some(Path::new("").to_path_buf())
    );
    assert_eq!(
        native_suffix_under(
            Path::new(r"\\server\share\Users\Alice\sub"),
            Path::new(r"\\?\UNC\SERVER\SHARE\users\alice"),
        ),
        Some(Path::new("sub").to_path_buf())
    );
    assert_eq!(
        native_suffix_under(Path::new(r"\\?\c:\Users\Me"), Path::new(r"C:\users\me")),
        Some(Path::new("").to_path_buf())
    );
    assert_eq!(
        native_suffix_under(Path::new(r"\\?\custom\a"), Path::new(r"\\?\CUSTOM\a")),
        Some(Path::new("").to_path_buf())
    );
    assert_eq!(
        native_suffix_under(Path::new(r"\\.\pipe\a"), Path::new(r"\\.\PIPE\a")),
        Some(Path::new("").to_path_buf())
    );
    assert_eq!(
        native_suffix_under(Path::new(r"C:\a"), Path::new(r"\\SERVER\SHARE\a")),
        None
    );
}

fn assert_non_utf8_alias_refuses_exemption(alias: &Path, fffd_dir: &Path) {
    let alias_str = alias.to_str().unwrap();
    let fffd_str = fffd_dir.to_str().unwrap();
    assert!(host_path_key(alias_str).is_none());
    assert!(parse_volume_spec(&format!("{alias_str}:/workspace")).is_none());
    let requested = requested_volumes_map(&[format!("{fffd_str}:/workspace")]);
    let bind = serde_json::json!([
        {"Type": "bind", "Source": alias_str, "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    assert!(cwd_bind_refusal(Some(&bind), &requested).is_some());
}

#[cfg(unix)]
#[test]
fn s15_unix_symlink_to_non_utf8_never_collides_with_replacement_char_exemption() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    let bad_dir = layout
        .hermes_root
        .join(OsString::from_vec(b"d_\xff".to_vec()));
    let fffd_dir = layout.hermes_root.join("d_\u{fffd}");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::create_dir_all(&fffd_dir).unwrap();
    let alias = layout.root.join("non-utf8-link");
    symlink(&bad_dir, &alias).unwrap();
    assert_non_utf8_alias_refuses_exemption(&alias, &fffd_dir);
}

#[cfg(windows)]
#[test]
fn s15_windows_junction_to_surrogate_never_collides_with_replacement_char_exemption() {
    use hermes_core::subprocess::CommandNoWindowExt;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::process::Command;

    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    let bad_dir = layout
        .hermes_root
        .join(OsString::from_wide(&[b'd' as u16, b'_' as u16, 0xD800]));
    let fffd_dir = layout.hermes_root.join("d_\u{fffd}");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::create_dir_all(&fffd_dir).unwrap();
    let alias = layout.root.join("surrogate-junction");
    let status = Command::new("cmd")
        .suppress_windows_console()
        .args(["/C", "mklink", "/J"])
        .arg(&alias)
        .arg(&bad_dir)
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed: {status}");
    assert!(std::fs::canonicalize(&alias).is_ok());
    assert_non_utf8_alias_refuses_exemption(&alias, &fffd_dir);
}
