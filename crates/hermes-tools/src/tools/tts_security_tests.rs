use super::*;

#[tokio::test]
async fn empty_nul_directory_like_drive_relative_and_namespace_paths_are_refused() {
    for raw in ["", "   ", "bad\0name.mp3"] {
        assert_invalid_param(raw, "Invalid output_path").await;
    }
    for raw in ["/", ".", "audio/", "audio\\", "audio/.", r"audio\."] {
        assert_invalid_param(raw, "not a directory").await;
    }
    for raw in [
        r"\\evil\share\speech.mp3",
        r"/\evil\share\speech.mp3",
        r"\/evil\share\speech.mp3",
        r"\\.\PhysicalDrive0",
        r"\\?\GLOBALROOT\Device\Harddisk0\speech.mp3",
        r"\??\C:\Windows\win.ini",
        r"\Device\HarddiskVolume1\speech.mp3",
        r"\GLOBAL??\C:\speech.mp3",
    ] {
        assert_exec_denied(raw, "namespace").await;
    }
    assert!(is_unc_or_nt_namespace("//evil/share/a.mp3", true));
    assert!(!is_unc_or_nt_namespace("//etc/passwd", false));

    let stub = StubFs::default();
    for raw in ["C:speech.mp3", "c:sub/speech.mp3", "C:"] {
        assert!(matches!(
            check_output_path_with(raw, &stub, true),
            Err(ToolError::InvalidParams(msg)) if msg.contains("drive-relative")
        ));
    }
    assert!(!is_drive_relative_path(r"C:\Temp\speech.mp3", true));
    assert!(!is_drive_relative_path("C:speech.mp3", false));
}

#[tokio::test]
async fn tilde_paths_expand_to_home_and_fail_closed_on_invalid_forms() {
    for raw in ["~", "~/", "~\\", "~///"] {
        assert_invalid_param(raw, "not a directory").await;
    }
    for raw in ["~/.bashrc", r"~\.bashrc", "~root/speech.mp3", "~alice"] {
        assert_exec_denied(raw, "Write denied").await;
    }

    let (ok_tilde, called, received) =
        run_with_output_path("~/hermes-tts-benign-nonexistent/speech.mp3").await;
    assert_eq!(ok_tilde.unwrap(), "synthesized");
    assert!(called);
    let expected_home = simplify_canonical_path(
        tokio::fs::canonicalize(dirs::home_dir().unwrap())
            .await
            .unwrap(),
    )
    .join("hermes-tts-benign-nonexistent")
    .join("speech.mp3");
    assert_eq!(received.as_deref(), expected_home.to_str());
}

#[tokio::test]
async fn tilde_expansion_enforces_existing_symlink_dir_and_missing_home_checks() {
    let missing_home = StubFs::default();
    assert!(matches!(
        check_output_path_with("~/speech.mp3", &missing_home, false),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("home directory")
    ));

    let tmp = tempfile::tempdir().unwrap();
    let home_fs = HomeOverrideFs {
        home: tmp.path().to_path_buf(),
    };
    let existing = tmp.path().join("existing.mp3");
    tokio::fs::write(&existing, "keep").await.unwrap();
    let victim = tmp.path().join("victim.txt");
    tokio::fs::write(&victim, "keep").await.unwrap();
    let link = tmp.path().join("link.mp3");
    create_file_symlink(&victim, &link).await;
    let subdir = tmp.path().join("subdir");
    tokio::fs::create_dir_all(&subdir).await.unwrap();

    assert!(matches!(
        check_output_path_with("~/existing.mp3", &home_fs, cfg!(windows)),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("already exists")
    ));
    assert!(matches!(
        check_output_path_with("~/link.mp3", &home_fs, cfg!(windows)),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("symlink")
    ));
    assert!(matches!(
        check_output_path_with("~/subdir", &home_fs, cfg!(windows)),
        Err(ToolError::InvalidParams(msg)) if msg.contains("not a directory")
    ));
    let resolved = check_output_path_with("~/nested/speech.mp3", &home_fs, cfg!(windows)).unwrap();
    let expected = simplify_canonical_path(tokio::fs::canonicalize(tmp.path()).await.unwrap())
        .join("nested")
        .join("speech.mp3");
    assert_eq!(resolved, expected.to_str().unwrap());
}

#[tokio::test]
async fn windows_ads_and_name_aliases_are_guarded_cross_platform() {
    let temp = std::env::temp_dir();
    for alias in [".env::$DATA", ".env.", ".env ", "id_rsa. ."] {
        assert_exec_denied(&temp.join(alias).to_string_lossy(), "Write denied").await;
    }
    let guard = CredentialGuard::path_only();
    assert!(check_credential_guard(&guard, &temp.join("speech_12:30.mp3")).is_ok());
    assert_eq!(strip_windows_name_aliases(Path::new("/tmp/ .")), None);

    let stub = StubFs::default();
    assert!(matches!(
        check_output_path_with("/work/victim.txt:hidden", &stub, true),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("alternate data stream")
    ));
    assert!(matches!(
        check_output_path_with("/work/.env::$DATA", &stub, false),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("Write denied")
    ));
    assert!(!has_windows_ads_colon(
        Path::new("/work/speech_12:30.mp3"),
        false
    ));

    let tmp = tempfile::tempdir().unwrap();
    let victim = tmp.path().join("victim.txt");
    tokio::fs::write(&victim, "keep").await.unwrap();
    let link = tmp.path().join("link.mp3");
    create_file_symlink(&victim, &link).await;
    let subdir = tmp.path().join("subdir");
    tokio::fs::create_dir_all(&subdir).await.unwrap();

    for base in [&victim, &link, &subdir] {
        let ads = format!("{}:hidden", base.display());
        let res = check_output_path_with(&ads, &RealOutputPathFs, true);
        assert!(
            matches!(&res, Err(ToolError::ExecutionFailed(msg)) if msg.contains("alternate data stream")),
            "{ads}: {res:?}"
        );
        #[cfg(windows)]
        assert_exec_denied(&ads, "alternate data stream").await;
    }
    #[cfg(windows)]
    assert_invalid_param("C:speech.mp3", "drive-relative").await;
}

#[tokio::test]
async fn symlinked_ancestor_blocks_protected_dangling_and_file_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let ssh_dir = tmp.path().join("project").join(".ssh");
    let work = tmp.path().join("work");
    tokio::fs::create_dir_all(&ssh_dir).await.unwrap();
    tokio::fs::create_dir_all(&work).await.unwrap();
    tokio::fs::write(ssh_dir.join("existing.mp3"), "secret-audio")
        .await
        .unwrap();

    let ssh_link = work.join("ssh_out");
    create_dir_symlink(&ssh_dir, &ssh_link).await;
    for candidate in [
        ssh_link.join("speech.mp3"),
        ssh_link.join("nested").join("speech.mp3"),
        ssh_link.join("existing.mp3"),
    ] {
        assert_exec_denied(&candidate.to_string_lossy(), "protected").await;
    }

    let dangling = work.join("dangling_out");
    create_dir_symlink(&tmp.path().join("missing_dir"), &dangling).await;
    assert_exec_denied(
        &dangling.join("speech.mp3").to_string_lossy(),
        "Write denied",
    )
    .await;

    let file_target = work.join("plain.txt");
    tokio::fs::write(&file_target, "plain").await.unwrap();
    let file_link = work.join("file_alias");
    create_file_symlink(&file_target, &file_link).await;
    assert_invalid_param(
        &file_link.join("speech.mp3").to_string_lossy(),
        "ancestor is not a directory",
    )
    .await;
}

#[tokio::test]
async fn symlinked_benign_ancestor_passes_canonical_path_to_backend() {
    let tmp = tempfile::tempdir().unwrap();
    let safe_dir = tmp.path().join("real_audio");
    let work = tmp.path().join("work");
    tokio::fs::create_dir_all(&safe_dir).await.unwrap();
    tokio::fs::create_dir_all(&work).await.unwrap();

    let safe_link = work.join("safe_out");
    create_dir_symlink(&safe_dir, &safe_link).await;
    let target = safe_link.join("nested").join("speech.mp3");
    let (res_safe, called_safe, received) = run_with_output_path(&target.to_string_lossy()).await;
    assert_eq!(res_safe.unwrap(), "synthesized");
    assert!(called_safe);
    let expected = simplify_canonical_path(tokio::fs::canonicalize(&safe_dir).await.unwrap())
        .join("nested")
        .join("speech.mp3");
    assert_eq!(received.as_deref(), expected.to_str());
}

#[cfg(windows)]
async fn make_windows_junction(target: &Path, link: &Path) {
    let status = tokio::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .status()
        .await
        .unwrap();
    assert!(status.success(), "mklink /J failed");
}

#[cfg(windows)]
#[tokio::test]
async fn windows_junction_ancestor_blocks_protected_target_and_resolves_safe_target() {
    let tmp = tempfile::tempdir().unwrap();
    let ssh_dir = tmp.path().join("project").join(".ssh");
    let safe_dir = tmp.path().join("safe_real");
    let work = tmp.path().join("work");
    tokio::fs::create_dir_all(&ssh_dir).await.unwrap();
    tokio::fs::create_dir_all(&safe_dir).await.unwrap();
    tokio::fs::create_dir_all(&work).await.unwrap();

    let junc_ssh = work.join("junc_ssh");
    make_windows_junction(&ssh_dir, &junc_ssh).await;
    for candidate in [junc_ssh.join("speech.mp3"), junc_ssh.clone()] {
        assert_exec_denied(&candidate.to_string_lossy(), "protected").await;
    }

    let junc_safe = work.join("junc_safe");
    make_windows_junction(&safe_dir, &junc_safe).await;
    let (res_ok, called_ok, received) =
        run_with_output_path(&junc_safe.join("speech.mp3").to_string_lossy()).await;
    assert_eq!(res_ok.unwrap(), "synthesized");
    assert!(called_ok);
    let expected = simplify_canonical_path(tokio::fs::canonicalize(&safe_dir).await.unwrap())
        .join("speech.mp3");
    assert_eq!(received.as_deref(), expected.to_str());
}

#[test]
fn metadata_and_path_helpers_handle_edge_cases() {
    assert_eq!(
        classify_metadata(Err(io::Error::from(io::ErrorKind::NotADirectory))).unwrap(),
        None
    );
    assert_eq!(
        classify_metadata(Err(io::Error::from(io::ErrorKind::PermissionDenied)))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );

    let bad_utf8 = non_utf8_path();
    assert_eq!(simplify_canonical_path(bad_utf8.clone()), bad_utf8);
    assert_eq!(
        simplify_canonical_path(PathBuf::from(r"\\?\C:\audio\speech.mp3")),
        PathBuf::from(r"C:\audio\speech.mp3")
    );
    assert_eq!(
        simplify_canonical_path(PathBuf::from(r"\\?\C:")),
        PathBuf::from("C:")
    );
    for unchanged in [
        r"\\?\C:relative",
        r"\\?\ab\foo",
        r"\\?\C",
        r"\\?\1:\foo",
        r"\\?\UNC\server\share\a.mp3",
    ] {
        assert_eq!(
            simplify_canonical_path(PathBuf::from(unchanged)),
            PathBuf::from(unchanged)
        );
    }
    assert!(matches!(
        path_to_utf8(&bad_utf8, "speech.mp3"),
        Err(ToolError::InvalidParams(msg)) if msg.contains("UTF-8")
    ));
}

#[test]
fn stub_fs_target_error_paths_fail_closed() {
    let raw = "/hermes-stub/sub/speech.mp3";
    let abs = normalize_path_lexical(Path::new(raw));
    let fail_abs = StubFs {
        fail_absolute: true,
        ..StubFs::default()
    };
    assert!(matches!(
        check_output_path_with(raw, &fail_abs, false),
        Err(ToolError::InvalidParams(msg)) if msg.contains("cwd unavailable")
    ));
    let mut fail_target_stat = StubFs::default();
    fail_target_stat.denied_entries.push(abs.clone());
    assert!(matches!(
        check_output_path_with(raw, &fail_target_stat, false),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("cannot inspect output_path")
    ));
    let mut fail_existing_canon = StubFs::default();
    fail_existing_canon
        .entries
        .insert(abs.clone(), Some(PathEntryKind::Directory));
    assert!(matches!(
        check_output_path_with(raw, &fail_existing_canon, false),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("cannot resolve output_path")
    ));
    let mut unc_symlink = StubFs::default();
    unc_symlink
        .entries
        .insert(abs.clone(), Some(PathEntryKind::Symlink));
    unc_symlink
        .link_targets
        .insert(abs.clone(), PathBuf::from(r"\\evil\share\speech.mp3"));
    assert!(matches!(
        check_output_path_with(raw, &unc_symlink, true),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("namespace")
    ));
    let mut loop_symlink = StubFs::default();
    loop_symlink
        .entries
        .insert(abs.clone(), Some(PathEntryKind::Symlink));
    loop_symlink.link_targets.insert(abs.clone(), abs);
    assert!(matches!(
        check_output_path_with(raw, &loop_symlink, false),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("symlink")
    ));
}

#[test]
fn stub_fs_ancestor_error_paths_fail_closed() {
    let raw = "/hermes-stub/sub/speech.mp3";
    let abs = normalize_path_lexical(Path::new(raw));
    let parent = abs.parent().unwrap().to_path_buf();
    let root = parent.parent().unwrap().to_path_buf();

    let mut fail_anc_stat = StubFs::default();
    fail_anc_stat.denied_entries.push(parent);
    assert!(matches!(
        check_output_path_with(raw, &fail_anc_stat, false),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("cannot inspect output_path ancestor")
    ));

    let no_anc = StubFs::default();
    assert!(matches!(
        check_output_path_with(raw, &no_anc, false),
        Err(ToolError::InvalidParams(msg)) if msg.contains("no existing ancestor directory")
    ));

    let mut fail_anc_canon = StubFs::default();
    fail_anc_canon
        .entries
        .insert(root.clone(), Some(PathEntryKind::Directory));
    assert!(matches!(
        check_output_path_with(raw, &fail_anc_canon, false),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("could not be resolved")
    ));

    let mut unc_anc = StubFs::default();
    unc_anc
        .entries
        .insert(root.clone(), Some(PathEntryKind::Directory));
    unc_anc
        .canonicals
        .insert(root.clone(), PathBuf::from(r"\\?\UNC\evil\share\dir"));
    assert!(matches!(
        check_output_path_with(raw, &unc_anc, true),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("namespace")
    ));

    let mut non_utf8_anc = StubFs::default();
    non_utf8_anc
        .entries
        .insert(root.clone(), Some(PathEntryKind::Directory));
    non_utf8_anc.canonicals.insert(root, non_utf8_path());
    assert!(matches!(
        check_output_path_with(raw, &non_utf8_anc, false),
        Err(ToolError::InvalidParams(msg)) if msg.contains("UTF-8")
    ));
}

#[test]
fn stub_fs_resolved_safe_root_enforces_canonical_containment() {
    let alias = normalize_path_lexical(Path::new("/hermes-stub/alias"));
    let sub = alias.join("sub");
    let real = normalize_path_lexical(Path::new("/hermes-stub/real"));
    let real_sub = real.join("sub");
    let outside = normalize_path_lexical(Path::new("/hermes-stub/outside"));

    let mut ok_stub = StubFs {
        safe_root: Some(alias.clone()),
        ..StubFs::default()
    };
    ok_stub.canonicals.insert(alias.clone(), real.clone());
    ok_stub
        .entries
        .insert(sub.clone(), Some(PathEntryKind::Symlink));
    ok_stub.canonicals.insert(sub.clone(), real_sub.clone());
    ok_stub
        .entries
        .insert(real_sub.clone(), Some(PathEntryKind::Directory));
    assert_eq!(
        check_output_path_with("/hermes-stub/alias/sub/speech.mp3", &ok_stub, false).unwrap(),
        real_sub.join("speech.mp3").to_str().unwrap()
    );

    ok_stub.canonicals.insert(sub, outside.clone());
    ok_stub
        .entries
        .insert(outside, Some(PathEntryKind::Directory));
    assert!(matches!(
        check_output_path_with("/hermes-stub/alias/sub/speech.mp3", &ok_stub, false),
        Err(ToolError::ExecutionFailed(msg)) if msg.contains("Write denied")
    ));

    let guard = CredentialGuard::path_only();
    for bad in [
        real.join(".env"),
        real.join(".env."),
        PathBuf::from("/etc/passwd"),
    ] {
        assert!(matches!(
            check_resolved_credential_guard(&guard, &bad, &ok_stub, false),
            Err(ToolError::ExecutionFailed(msg)) if msg.contains("Write denied")
        ));
    }
}

#[test]
fn stub_fs_safe_root_error_paths_fail_closed() {
    let guard = CredentialGuard::path_only();
    let alias = normalize_path_lexical(Path::new("/hermes-stub/alias"));
    let target = normalize_path_lexical(Path::new("/hermes-stub/real/speech.mp3"));

    let fail_abs = StubFs {
        safe_root: Some(alias.clone()),
        fail_absolute: true,
        ..StubFs::default()
    };
    assert!(check_resolved_credential_guard(&guard, &target, &fail_abs, false).is_err());

    let mut denied_root = StubFs {
        safe_root: Some(alias.clone()),
        ..StubFs::default()
    };
    denied_root.denied_entries.push(alias.clone());
    assert!(check_resolved_credential_guard(&guard, &target, &denied_root, false).is_err());

    let mut dangling = StubFs {
        safe_root: Some(alias.clone()),
        ..StubFs::default()
    };
    dangling
        .entries
        .insert(alias.clone(), Some(PathEntryKind::Symlink));
    assert!(check_resolved_credential_guard(&guard, &target, &dangling, false).is_err());

    let mut unc = StubFs {
        safe_root: Some(alias.clone()),
        ..StubFs::default()
    };
    unc.canonicals
        .insert(alias, PathBuf::from(r"\\?\UNC\evil\share"));
    assert!(check_resolved_credential_guard(&guard, &target, &unc, true).is_err());
}

#[test]
fn stub_fs_safe_root_handles_non_utf8_and_tilde_home() {
    let guard = CredentialGuard::path_only();
    let real = normalize_path_lexical(Path::new("/hermes-stub/real"));
    let target = real.join("speech.mp3");

    let bad_utf8 = non_utf8_path();
    let mut non_utf8 = StubFs {
        safe_root: Some(bad_utf8.clone()),
        ..StubFs::default()
    };
    non_utf8.canonicals.insert(bad_utf8, real.clone());
    assert!(check_resolved_credential_guard(&guard, &target, &non_utf8, false).is_ok());

    let mut tilde = StubFs {
        home: Some(real.clone()),
        safe_root: Some(PathBuf::from("~")),
        ..StubFs::default()
    };
    tilde.canonicals.insert(real.clone(), real);
    assert!(check_resolved_credential_guard(&guard, &target, &tilde, false).is_ok());
}
