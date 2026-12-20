use super::*;

#[test]
fn read_file_refuses_nt_namespace_and_attacker_unc_paths_before_backend_io() {
    for path in [
        r"\??\C:\notes.md",
        r"\\.\PhysicalDrive0",
        "//./pipe/fixture",
        r"\\?\UNC\fixture-host\share\notes.md",
        r"\\?\GLOBALROOT\Device\HarddiskVolume1\notes.md",
        r"\Device\Mup\attacker\share\file",
        r"\Device\HarddiskVolume1\notes.md",
        r"\GLOBAL??\C:\notes.md",
        r"\\?\C:",
    ] {
        let (result, calls) = run_read(&[("TERMINAL_ENV", None)], path);
        let err = result.expect_err(&format!("{path} must be refused"));
        assert!(
            err.to_string().contains("NT or device namespace"),
            "{path}: {err}"
        );
        assert_eq!(calls, 0, "{path} touched backend");
    }

    for path in [
        r"\\fixture-pc.attacker.com\share\file",
        r"\\fixture-pc.attacker.com\C$\public.txt",
    ] {
        let (result, calls) = run_read(
            &[
                ("TERMINAL_ENV", None),
                ("COMPUTERNAME", Some(Path::new("FIXTURE-PC"))),
                ("USERDNSDOMAIN", Some(Path::new("corp.example"))),
            ],
            path,
        );
        let err = result.expect_err(&format!("{path} must be refused"));
        assert!(
            err.to_string().contains("NT or device namespace"),
            "{path}: {err}"
        );
        assert_eq!(calls, 0, "{path} touched backend");
    }

    let (ok, calls) = run_read(&[("TERMINAL_ENV", None)], r"\\?\C:\fixture\notes.md");
    assert!(ok.is_ok(), "drive long path was refused: {ok:?}");
    assert_eq!(calls, 1);
}

#[cfg(windows)]
fn loopback_share_paths(path: &Path) -> (String, String) {
    let canonical = std::fs::canonicalize(path).expect("canonical path");
    let plain = canonical.to_string_lossy();
    let plain = plain.strip_prefix("\\\\?\\").unwrap_or(&plain);
    let (drive, rest) = plain.split_once(':').expect("drive path");
    (
        format!(r"\\localhost\{drive}${rest}"),
        format!(r"\\?\UNC\localhost\{drive}${rest}"),
    )
}

#[cfg(windows)]
fn assert_windows_loopback_blocked(
    env: &[(&str, Option<&Path>)],
    blocked: &[&str],
    share_hermes: &str,
    share_skills: &str,
    share_public: &str,
) {
    crate::test_env::with_env(env, || {
        for candidate in blocked {
            let err = check_read_path_access(candidate, true)
                .expect_err(&format!("{candidate} must be blocked"));
            assert!(
                err.to_string().contains("Access denied"),
                "{candidate}: {err}"
            );
            assert!(local_directory_listing(candidate).is_err(), "{candidate}");
        }
        for allowed_dir in [share_hermes, share_skills] {
            let effective = check_read_path_access(allowed_dir, true).expect("loopback dir ok");
            assert_eq!(
                PathBuf::from(&effective),
                hermes_config::file_safety::canonical_local_io_path(Path::new(allowed_dir))
            );
            let listing = local_directory_listing(&effective)
                .expect("loopback dir check")
                .expect("loopback dir listing");
            for blocked_entry in ["auth.json", "vault", ".hub"] {
                assert!(
                    !listing.contains(blocked_entry),
                    "leaked {blocked_entry} in:\n{listing}"
                );
            }
        }
        let effective_pub = check_read_path_access(share_public, true).expect("public loopback");
        assert_eq!(
            PathBuf::from(&effective_pub),
            hermes_config::file_safety::canonical_local_io_path(Path::new(share_public))
        );
    });
}

#[cfg(windows)]
struct RecordingBackend(std::sync::Mutex<Vec<String>>);

#[cfg(windows)]
#[async_trait]
impl TerminalBackend for RecordingBackend {
    async fn execute_command(
        &self,
        _: &str,
        _: Option<u64>,
        _: Option<&str>,
        _: bool,
        _: bool,
    ) -> Result<CommandOutput, AgentError> {
        unreachable!()
    }
    async fn read_file(
        &self,
        path: &str,
        _: Option<u64>,
        _: Option<u64>,
    ) -> Result<String, AgentError> {
        self.0.lock().unwrap().push(path.to_owned());
        Ok(format!("read:{path}"))
    }
    async fn write_file(&self, _: &str, _: &str) -> Result<(), AgentError> {
        unreachable!()
    }
    async fn file_exists(&self, _: &str) -> Result<bool, AgentError> {
        Ok(true)
    }
}

#[cfg(windows)]
fn assert_windows_loopback_io_parity(
    env: &[(&str, Option<&Path>)],
    blocked: &[&str],
    share_public: &str,
) {
    for candidate in blocked {
        let (result, calls) = run_read(env, candidate);
        let err = result.expect_err(&format!("{candidate} must be refused"));
        assert!(
            err.to_string().contains("Access denied"),
            "{candidate}: {err}"
        );
        assert_eq!(calls, 0, "{candidate} touched backend");
        let local_err =
            run_local_backend_read(env, candidate).expect_err(&format!("{candidate} local err"));
        assert!(
            local_err.to_string().contains("Access denied"),
            "{local_err}"
        );
    }

    let expected_io = hermes_config::file_safety::canonical_local_io_path(Path::new(share_public))
        .to_string_lossy()
        .into_owned();
    crate::test_env::with_env(env, || {
        let backend = Arc::new(RecordingBackend(std::sync::Mutex::new(Vec::new())));
        let handler = ReadFileHandler::new(backend.clone());
        let res = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(handler.execute(json!({ "path": share_public })))
            .expect("recording backend read");
        assert_eq!(res, format!("read:{expected_io}"));
        assert_eq!(*backend.0.lock().unwrap(), vec![expected_io]);
    });
    assert_eq!(
        run_local_backend_read(env, share_public).expect("local backend public loopback"),
        "fixture\n"
    );
}

#[cfg(windows)]
fn assert_windows_links_and_junctions_hidden(
    env: &[(&str, Option<&Path>)],
    hermes_home: &Path,
    outside: &Path,
    share_auth: &str,
    share_hub: &str,
) {
    let vault_junc = outside.join("vault-junc");
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&vault_junc)
        .arg(hermes_home.join("vault"))
        .stdout(std::process::Stdio::null())
        .status()
        .expect("mklink /J");
    assert!(made.success(), "mklink /J");
    let (res, calls) = run_read(env, vault_junc.join("secret.txt").to_str().expect("utf-8"));
    assert!(res.is_err());
    assert_eq!(calls, 0);

    let mut hidden_names = vec!["vault-junc"];
    let unc_link = outside.join("unc-link");
    if let Err(err) = std::os::windows::fs::symlink_file(r"\\?\UNC\attacker\share\file", &unc_link)
    {
        assert!(std::env::var_os("CI").is_none(), "symlink_file: {err}");
    } else {
        let dev_link = outside.join("dev-link");
        std::os::windows::fs::symlink_file(r"\\.\PhysicalDrive0", &dev_link).expect("dev link");
        let loop_auth_link = outside.join("loop-auth-link");
        std::os::windows::fs::symlink_file(share_auth, &loop_auth_link).expect("loop auth link");
        let loop_hub_link = outside.join("loop-hub-link");
        std::os::windows::fs::symlink_file(share_hub, &loop_hub_link).expect("loop hub link");
        for link in [&unc_link, &dev_link, &loop_auth_link, &loop_hub_link] {
            let (result, calls) = run_read(env, link.to_str().expect("utf-8"));
            let err = result.expect_err(&format!("{} must be refused", link.display()));
            assert!(err.to_string().contains("Access denied"), "{err}");
            assert_eq!(calls, 0);
        }
        hidden_names.extend(["unc-link", "dev-link", "loop-auth-link", "loop-hub-link"]);
    }
    let (listing_res, calls) = run_read(env, outside.to_str().expect("utf-8"));
    let listing = listing_res.expect("outside listing");
    assert_eq!(calls, 0);
    assert!(listing.contains("public.md"), "{listing}");
    for hidden in hidden_names {
        assert!(!listing.contains(hidden), "leaked {hidden} in:\n{listing}");
    }
}

#[cfg(windows)]
#[test]
fn windows_read_guard_and_listings_refuse_loopback_unc_and_link_hops() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = home.join(".reformed-agent");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).expect("outside");
    touch(&hermes_home.join("auth.json"));
    touch(&hermes_home.join("vault").join("secret.txt"));
    touch(&hermes_home.join("skills").join(".hub").join("index.json"));
    touch(&outside.join("public.md"));

    let (share_hermes, unc_hermes) = loopback_share_paths(&hermes_home);
    let (share_outside, _) = loopback_share_paths(&outside);
    let share_skills = format!(r"{share_hermes}\skills");
    let share_auth = format!(r"{share_hermes}\auth.json");
    let share_vault = format!(r"{share_hermes}\vault");
    let share_vault_secret = format!(r"{share_hermes}\vault\secret.txt");
    let share_hub = format!(r"{share_hermes}\skills\.hub\index.json");
    let share_public = format!(r"{share_outside}\public.md");
    let unc_skills = format!(r"{unc_hermes}\skills");
    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];
    let blocked = [
        share_auth.as_str(),
        share_vault.as_str(),
        share_vault_secret.as_str(),
        share_hub.as_str(),
        unc_hermes.as_str(),
        unc_skills.as_str(),
        r"\\attacker\share\dir",
    ];
    assert_windows_loopback_blocked(&env, &blocked, &share_hermes, &share_skills, &share_public);
    assert_windows_loopback_io_parity(&env, &blocked[..6], &share_public);
    assert_windows_links_and_junctions_hidden(
        &env,
        &hermes_home,
        &outside,
        &share_auth,
        &share_hub,
    );
}

#[test]
fn check_read_path_access_rejects_nt_and_remote_unc_before_mapping_and_maps_loopback() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = home.join(".reformed-agent");
    std::fs::create_dir_all(&hermes_home).expect("hermes_home");
    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];
    crate::test_env::with_env(&env, || {
        for bad in [
            r"\??\C:\notes.md",
            r"\\?\UNC\localhost\C$\notes.md",
            r"\\attacker\share\notes.md",
        ] {
            let err = check_read_path_access(bad, true).expect_err(bad);
            assert!(err.to_string().contains("NT or device namespace"), "{err}");
        }
        let loopback = r"\\localhost\C$\fixture\notes.md";
        assert_eq!(
            check_read_path_access_for(loopback, true, true).expect("loopback windows ok"),
            r"C:\fixture\notes.md"
        );
        assert_eq!(
            check_read_path_access(loopback, false).expect("non-local unmapped"),
            loopback
        );
    });
    let unc_home = Path::new("//localhost/C$/Users/me");
    let unc_env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(unc_home)),
        ("USERPROFILE", Some(unc_home)),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];
    crate::test_env::with_env(&unc_env, || {
        let mapped = check_read_path_access_for("~/notes.txt", true, true);
        let unmapped = check_read_path_access_for("~/notes.txt", true, false);
        #[cfg(windows)]
        for result in [mapped, unmapped] {
            // Native profile discovery refuses to enumerate even a loopback UNC home.
            let err = result.unwrap_err();
            assert!(
                err.to_string()
                    .contains("Cannot enumerate protected profiles"),
                "{err}"
            );
        }
        #[cfg(not(windows))]
        {
            let mapped_home = mapped.expect("mapped unc home");
            assert!(mapped_home.starts_with(r"C:\Users\me"), "{mapped_home}");
            assert_eq!(
                unmapped.expect("unmapped non-win"),
                "//localhost/C$/Users/me/notes.txt"
            );
        }
    });
}

#[test]
fn check_read_path_access_returns_expanded_local_and_tilde_paths() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("cwd");
    let hermes_home = home.join(".reformed-agent");
    std::fs::create_dir_all(&hermes_home).expect("hermes_home");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
        ("TERMINAL_CWD", Some(cwd.as_path())),
    ];
    crate::test_env::with_env(&env, || {
        assert_eq!(
            check_read_path_access("~/notes.txt", true).expect("local tilde"),
            home.join("notes.txt").to_string_lossy()
        );
        assert_eq!(
            check_read_path_access("sub/notes.txt", true).expect("local relative"),
            cwd.join("sub").join("notes.txt").to_string_lossy()
        );
        assert_eq!(
            check_read_path_access("~/notes.txt", false).expect("non-local tilde"),
            "~/notes.txt"
        );
    });
}

#[test]
fn local_directory_listing_with_blocks_protected_canonical_targets() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = home.join(".reformed-agent");
    let safe_dir = tmp.path().join("safe");
    let regular_file = safe_dir.join("notes.txt");
    std::fs::create_dir_all(hermes_home.join("vault")).expect("vault");
    std::fs::create_dir_all(home.join(".ssh")).expect("ssh");
    std::fs::create_dir_all(&safe_dir).expect("safe");
    std::fs::write(&regular_file, "ok\n").expect("write");
    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];
    crate::test_env::with_env(&env, || {
        let safe_str = safe_dir.to_str().expect("utf-8");
        assert!(local_directory_listing_with(safe_str, |_| Ok(hermes_home.join("vault"))).is_err());
        assert!(local_directory_listing_with(safe_str, |_| Ok(home.join(".ssh"))).is_err());
        assert!(local_directory_listing("~nobody").is_err());
        assert_eq!(
            local_directory_listing(regular_file.to_str().expect("utf-8")).expect("regular ok"),
            None
        );
        let gone = || Err(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"));
        assert_eq!(
            local_directory_listing_with(safe_str, |_| gone()).expect("ok"),
            None
        );
    });
}

#[test]
fn read_file_propagates_listing_security_refusal_without_calling_backend() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = home.join(".reformed-agent");
    let safe_dir = tmp.path().join("safe");
    std::fs::create_dir_all(&hermes_home).expect("hermes_home");
    std::fs::create_dir_all(home.join(".ssh")).expect("ssh");
    std::fs::create_dir_all(&safe_dir).expect("safe");
    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];
    let backend = Arc::new(CountingBackend(AtomicUsize::new(0)));
    let handler = ReadFileHandler::new(backend.clone());
    let safe_str = safe_dir.to_str().expect("utf-8").to_owned();
    let ssh_dir = home.join(".ssh");
    let result = crate::test_env::with_env(&env, || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(
                handler.execute_with(json!({ "path": safe_str }), move |p, guard, safety| {
                    local_directory_listing_with_guards(p, guard, safety, move |_| Ok(ssh_dir))
                }),
            )
    });
    let err = result.expect_err("listing security error must not fall back to backend");
    assert!(err.to_string().contains("Access denied"), "{err}");
    let panic_res = crate::test_env::with_env(&env, || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(handler.execute_with(json!({ "path": safe_str }), |_, _, _| panic!("boom")))
    });
    assert!(panic_res.is_err());
    assert_eq!(backend.0.load(Ordering::SeqCst), 0);
}
