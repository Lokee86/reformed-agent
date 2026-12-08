#[tokio::test]
async fn profile_import_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let m = config_err(profile(tmp.path(), "import", ProfileArgs::default()).await);
    assert!(m.contains("profile import usage"));
    let missing = tmp.path().join("nope.yaml");
    let m = config_err(
        profile(
            tmp.path(),
            "import",
            ProfileArgs {
                name: Some(missing.to_str().unwrap().to_string()),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("source not found"));

    let src_dir = tmp.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let src = src_dir.join("team.yaml");
    std::fs::write(&src, "name: orig\nmodel: m\n").unwrap();
    let src_str = src.to_str().unwrap().to_string();

    profile(
        tmp.path(),
        "import",
        ProfileArgs {
            name: Some(src_str.clone()),
            alias_name: s(" tm "),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let v = load_profile_yaml(&pdir(tmp.path()).join("team.yaml")).unwrap();
    assert_eq!(v["name"].as_str(), Some("team"));
    assert_eq!(v["model"].as_str(), Some("m"));
    assert_eq!(
        read_aliases(tmp.path()).get("tm").map(String::as_str),
        Some("team")
    );

    let m = config_err(
        profile(
            tmp.path(),
            "import",
            ProfileArgs {
                name: Some(src_str.clone()),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(m.contains("re-run with -y"));

    profile(
        tmp.path(),
        "import",
        ProfileArgs {
            name: Some(src_str.clone()),
            import_name: s("team"),
            yes: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    profile(
        tmp.path(),
        "import",
        ProfileArgs {
            name: Some(src_str),
            import_name: s("other"),
            secondary: s("zz"),
            no_alias: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(pdir(tmp.path()).join("other.yaml").exists());
    assert!(!read_aliases(tmp.path()).contains_key("zz"));
}

#[tokio::test]
async fn profile_unknown_action_is_ok_and_noop() {
    let tmp = tempfile::tempdir().unwrap();
    profile(tmp.path(), "frobnicate", ProfileArgs::default())
        .await
        .unwrap();
    assert!(!pdir(tmp.path()).exists());
}

#[tokio::test]
async fn logs_missing_and_present() {
    let tmp = tempfile::tempdir().unwrap();
    run_logs(cli_for(tmp.path()), 10, false).await.unwrap();

    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("hermes.log"), "one\ntwo\nthree\n").unwrap();
    run_logs(cli_for(tmp.path()), 2, false).await.unwrap();
    run_logs(cli_for(tmp.path()), 100, false).await.unwrap();
}

#[tokio::test]
async fn dashboard_refuses_non_local_without_insecure() {
    let tmp = tempfile::tempdir().unwrap();
    let m =
        config_err(run_dashboard(cli_for(tmp.path()), " 0.0.0.0 ".into(), 8080, true, false).await);
    assert!(m.contains("--insecure"));
    assert!(!tmp.path().join("config.yaml").exists());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod local_operator_commands {
    use super::*;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        process::{Command, Stdio},
    };

    fn isolated(test: &str, run: impl FnOnce(&Path)) {
        const ROOT: &str = "HERMES_STATUS_FIXTURE_ROOT";

        if let Some(path) = std::env::var_os(ROOT) {
            let root = Path::new(&path);
            assert_eq!(root, std::env::current_dir().unwrap().as_path());
            run(root);
            return;
        }

        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap()); // nosemgrep: rust.lang.security.current-exe.current-exe
        child
            .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
            .current_dir(&root)
            .stdin(Stdio::null())
            .env_clear()
            .env(ROOT, &root)
            .env("HOME", &root)
            .env("HERMES_HOME", &root)
            .env("PATH", &root)
            .env("TMPDIR", &root);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            child.env(
                "LLVM_PROFILE_FILE",
                std::env::current_dir().unwrap().join(profile),
            );
        }

        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{test}: {}\n{stdout}\n{stderr}",
            output.status
        );
    }

    fn write_executable(path: &Path, script: &str) {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    struct NoBrowserGuard(Option<std::ffi::OsString>);

    impl NoBrowserGuard {
        fn set(val: Option<&str>) -> Self {
            let prev = std::env::var_os("HERMES_NO_BROWSER");
            if let Some(v) = val {
                std::env::set_var("HERMES_NO_BROWSER", v);
            } else {
                std::env::remove_var("HERMES_NO_BROWSER");
            }
            Self(prev)
        }
    }

    impl Drop for NoBrowserGuard {
        fn drop(&mut self) {
            if let Some(prev) = self.0.take() {
                std::env::set_var("HERMES_NO_BROWSER", prev);
            } else {
                std::env::remove_var("HERMES_NO_BROWSER");
            }
        }
    }

    #[test]
    fn dashboard_opener_passes_one_url_argument_and_reports_errors() {
        isolated(
            "dashboard_opener_passes_one_url_argument_and_reports_errors",
            |root| {
                let _clear = NoBrowserGuard::set(None);
                #[cfg(target_os = "macos")]
                let opener = root.join("open");
                #[cfg(target_os = "linux")]
                let opener = root.join("xdg-open");
                let url = "http://127.0.0.1:24680/?case=wattle&theme=dark";
                assert!(matches!(
                    try_open_url(url),
                    Err(AgentError::Io(message)) if message.contains("open browser command failed")
                ));
                hermes_cli::spawn_open_url(url);

                write_executable(
                    &opener,
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/browser-url\"\n",
                );
                try_open_url(url).unwrap();
                assert_eq!(
                    fs::read_to_string(root.join("browser-url")).unwrap(),
                    format!("{url}\n")
                );

                write_executable(&opener, "#!/bin/sh\nexit 37\n");
                assert!(matches!(
                    try_open_url(url),
                    Err(AgentError::Io(message)) if message.contains("open browser command exited") && message.contains("37")
                ));

                {
                    let _disabled = NoBrowserGuard::set(Some("1"));
                    try_open_url(url).unwrap();
                    let _re_enabled = NoBrowserGuard::set(None);
                    assert!(try_open_url(url).is_err());
                }
            },
        );
    }

    #[test]
    fn debug_report_lists_enabled_platforms_and_preserves_the_tail_with_invalid_config() {
        isolated(
            "debug_report_lists_enabled_platforms_and_preserves_the_tail_with_invalid_config",
            |root| {
                let cli = cli_for(root);
                assert_eq!(hermes_state_root(&cli), root);
                let config = root.join("config.yaml");
                fs::write(
                    &config,
                    "platforms:\n  telegram:\n    enabled: true\n  discord:\n    enabled: false\n  slack:\n    enabled: true\n",
                )
                .unwrap();
                let logs = root.join("logs");
                fs::create_dir(&logs).unwrap();
                fs::write(
                    logs.join("hermes.log"),
                    "older fixture line\nnewest fixture line\n",
                )
                .unwrap();

                #[cfg(target_os = "macos")]
                {
                    let plist = gateway_launchd_plist_path().unwrap();
                    assert!(plist.starts_with(root));
                    fs::create_dir_all(plist.parent().unwrap()).unwrap();
                    fs::write(plist, "fixture\n").unwrap();
                    write_executable(&root.join("launchctl"), "#!/bin/sh\n[ \"$1\" = print ]\n");
                }

                let report = collect_debug_report(&cli, 1).unwrap();
                assert!(report.contains("- enabled_platforms: slack, telegram\n"));
                assert!(report.contains("newest fixture line"));
                assert!(!report.contains("older fixture line"));
                #[cfg(target_os = "macos")]
                assert!(report.contains("- gateway_service: Gateway service: installed"));

                fs::write(config, "[invalid YAML").unwrap();
                let report = collect_debug_report(&cli, 1).unwrap();
                assert!(report.contains("- enabled_platforms: (none)\n"));
                assert!(report.contains("newest fixture line"));
            },
        );
    }
}

#[tokio::test]
async fn debug_actions() {
    let tmp = tempfile::tempdir().unwrap();
    let cli = cli_for(tmp.path());
    let reports = debug_reports_dir_for_cli(&cli);
    if !reports.starts_with(tmp.path()) {
        return;
    }

    run_debug(cli_for(tmp.path()), Some("list".into()), None, 5, 30, true)
        .await
        .unwrap();
    assert!(reports.exists());

    let keep = reports.join("keep.md");
    std::fs::write(&keep, "x").unwrap();
    run_debug(cli_for(tmp.path()), Some("list".into()), None, 5, 30, true)
        .await
        .unwrap();
    assert!(keep.exists());

    let m = config_err(
        run_debug(
            cli_for(tmp.path()),
            Some("delete".into()),
            None,
            5,
            30,
            true,
        )
        .await,
    );
    assert!(m.contains("debug delete requires"));

    let target = tmp.path().join("report.md");
    std::fs::write(&target, "r").unwrap();
    run_debug(
        cli_for(tmp.path()),
        Some("delete".into()),
        Some(format!("file://{}", target.display())),
        5,
        30,
        true,
    )
    .await
    .unwrap();
    assert!(!target.exists());
    run_debug(
        cli_for(tmp.path()),
        Some("delete".into()),
        Some(target.to_str().unwrap().to_string()),
        5,
        30,
        true,
    )
    .await
    .unwrap();

    let m =
        config_err(run_debug(cli_for(tmp.path()), Some("bogus".into()), None, 5, 30, true).await);
    assert!(m.contains("Unknown debug action 'bogus'"));
}

#[tokio::test]
async fn debug_share_local_prunes_and_writes_report() {
    let tmp = tempfile::tempdir().unwrap();
    let cli = cli_for(tmp.path());
    let reports = debug_reports_dir_for_cli(&cli);
    if !reports.starts_with(tmp.path()) {
        return;
    }
    let pid_path = gateway_pid_path_for_cli(&cli);
    if pid_path.starts_with(tmp.path()) {
        if let Some(parent) = pid_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&pid_path, std::process::id().to_string()).unwrap();
    }
    std::fs::create_dir_all(&reports).unwrap();
    let old = reports.join("old-debug-report.md");
    std::fs::write(&old, "old").unwrap();
    age_file(&old);
    let store = debug_pending_pastes_path(&reports);
    std::fs::write(
        &store,
        serde_json::to_string(&vec![PendingPasteDelete {
            url: "https://paste.rs/old".into(),
            expires_at_unix: 1,
        }])
        .unwrap(),
    )
    .unwrap();

    run_debug(cli, Some("share".into()), None, 5, 1, true)
        .await
        .unwrap();
    assert!(!old.exists());
    assert!(!store.exists());
    let reports_written: Vec<PathBuf> = std::fs::read_dir(&reports)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().ends_with("-debug-report.md"))
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(reports_written.len(), 1);
    let body = std::fs::read_to_string(&reports_written[0]).unwrap();
    assert!(body.starts_with("# Hermes Debug Report"));
    assert!(body.contains("- gateway_pid:"));
}

#[tokio::test]
async fn debug_upload_records_success_and_retains_local_report_on_failure() {
    use wiremock::matchers::{body_string, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let production_request = debug_paste_upload_request().build().unwrap();
    assert_eq!(production_request.method(), reqwest::Method::POST);
    assert_eq!(production_request.url().as_str(), "https://paste.rs/");

    let server = MockServer::start().await;
    assert!(server.address().ip().is_loopback());
    let paste_url = "https://paste.rs/fixture-report";
    let report = "# Fixture diagnostics\n\nService ready.\n";
    for (route, status, response) in [
        ("/available", 201, format!(" {paste_url}\n")),
        (
            "/unavailable",
            503,
            "https://paste.rs/rejected-fixture".to_string(),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .and(header("Content-Type", "text/plain; charset=utf-8"))
            .and(body_string(report))
            .respond_with(ResponseTemplate::new(status).set_body_string(response))
            .expect(1)
            .mount(&server)
            .await;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    for (target, shared) in [
        (format!("{}/available", server.uri()), true),
        (format!("{}/unavailable", server.uri()), false),
        ("invalid URL".to_string(), false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let reports_dir = temp.path();
        let assert_report_saved = || {
            let reports: Vec<_> = std::fs::read_dir(reports_dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.to_string_lossy().ends_with("-debug-report.md"))
                .collect();
            assert_eq!(reports.len(), 1);
            assert_eq!(std::fs::read_to_string(&reports[0]).unwrap(), report);
        };
        let started = jiff::Timestamp::now().as_second();
        share_debug_report(reports_dir, report.to_string(), 2, false, || {
            assert_report_saved();
            client.post(target)
        })
        .await
        .unwrap();
        let latest = jiff::Timestamp::now().as_second();
        assert_report_saved();
        let pending = debug_pending_pastes_path(reports_dir);
        if shared {
            let entries: Vec<PendingPasteDelete> =
                serde_json::from_slice(&std::fs::read(pending).unwrap()).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].url, paste_url);
            assert!((started + 172_800..=latest + 172_800).contains(&entries[0].expires_at_unix));
        } else {
            assert!(!pending.exists());
        }
    }
}

#[test]
fn status_runs_with_route_health_variants() {
    let tmp = tempfile::tempdir().unwrap();
    let cli = cli_for(tmp.path());
    let rh = route_health_state_path_for_cli(&cli);
    if rh.starts_with(tmp.path()) {
        if let Some(parent) = rh.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&rh, "{ not json").unwrap();
        run_status(cli_for(tmp.path())).unwrap();
        std::fs::write(
            &rh,
            r#"{"summary":{"overall":"healthy","entries":3,"average_score":0.75}}"#,
        )
        .unwrap();
        run_status(cli_for(tmp.path())).unwrap();
        assert!(rh.exists());
    } else {
        run_status(cli).unwrap();
    }
}
