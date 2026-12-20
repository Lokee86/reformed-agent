fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

#[test]
fn github_repo_comes_from_the_origin_remote() {
    crate::test_env::with_env(&[], || {
        let tmp = tempfile::tempdir().unwrap();
        git(tmp.path(), &["init", "-q"]);
        git(
            tmp.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/croft/manor.git",
            ],
        );
        assert_eq!(
            github_repo_from_remote(tmp.path()).unwrap(),
            ("croft".to_string(), "manor".to_string())
        );
    });
}

/// A config key naming a FIFO makes git wait for a writer that never
/// comes; the remote lookup must give up on it.
#[cfg(unix)]
#[test]
fn github_repo_lookup_gives_up_on_a_git_call_that_hangs() {
    crate::test_env::with_env(&[], || {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        let fifo = tmp.path().join("fifo");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        git(&repo, &["config", "include.path", fifo.to_str().unwrap()]);

        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(github_repo_from_remote(&repo).is_err()));
        assert!(finished
            .recv_timeout(Duration::from_secs(20))
            .expect("the remote lookup hung"));
    });
}

#[test]
fn edge_cases_for_anchors_github_skills_symbols_subagent_and_kernels() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));

    // hash_edit replace_anchor error (line 474) & find_recovered_anchor empty needle (564).
    let target = tmp.path().join("demo.txt");
    fs::write(&target, "hello\n").unwrap();
    assert!(rt
        .block_on(hash_edit(json!({
            "path": target,
            "old_string": "missing",
            "new_string": "x"
        })))
        .is_err());
    assert!(find_recovered_anchor("abc", "").is_none());

    // github_resource_at with GITHUB_TOKEN against local loopback server (740-742).
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let mut srv = rt.spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let timeout = std::time::Duration::from_secs(5);
        let (mut stream, _) = tokio::time::timeout(timeout, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut buf = [0u8; 1024];
        let _ = tokio::time::timeout(timeout, stream.read(&mut buf)).await;
        let _ = tokio::time::timeout(
            timeout,
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"),
        )
        .await;
    });
    let gh_res =
        crate::test_env::with_env(&[("GITHUB_TOKEN", Some(Path::new("test-token")))], || {
            rt.block_on(github_resource_at(
                &format!("http://{addr}"),
                "pulls",
                "o/r/1",
            ))
        });
    let _ = rt.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut srv).await
    });
    srv.abort();
    assert_eq!(gh_res.unwrap(), "{}");

    // parse_github_spec single-number form (769-771).
    let _ = parse_github_spec("42");

    // find_named_skill nested match (848).
    let nested_skill = tmp.path().join("skills_root").join("cat").join("my_skill");
    fs::create_dir_all(&nested_skill).unwrap();
    fs::write(nested_skill.join("SKILL.md"), "# My Skill").unwrap();
    assert_eq!(
        find_named_skill(&tmp.path().join("skills_root"), "my_skill"),
        Some(nested_skill.join("SKILL.md"))
    );

    // extract_symbols unknown extension (1213), find_references invalid utf8 (1249).
    assert!(extract_symbols(Path::new("notes.txt"), "fn a() {}").is_empty());
    let bad_rs = tmp.path().join("bad.rs");
    fs::write(&bad_rs, [0xff_u8, 0xfe]).unwrap();
    assert!(find_references(&bad_rs, "foo", 10).is_empty());

    // ast_replace skipping file with 0 matches (1644).
    let ast_dir = tmp.path().join("ast_dir");
    fs::create_dir_all(&ast_dir).unwrap();
    fs::write(ast_dir.join("a.rs"), "fn alpha() {}\n").unwrap();
    fs::write(ast_dir.join("b.rs"), "fn beta() {}\n").unwrap();
    let replaced = rt
        .block_on(ast_search(json!({
            "action": "replace",
            "path": ast_dir,
            "pattern": "alpha",
            "replacement": "gamma",
            "dry_run": true
        })))
        .unwrap();
    assert!(replaced.contains("a.rs"));

    // collect_text_files hitting max (2643) & is_text_path .sh (2697).
    assert_eq!(collect_text_files(&ast_dir, 1).len(), 1);
    assert!(is_text_path(Path::new("run.sh")));

    // subagent_file on nonexistent workspace (2023).
    assert!(subagent_file(&state, "uncreated_agent", "notes.txt").is_ok());

    // subagent create (no worktree), write (1950), write protected credential (1941-1944),
    // remove (1981).
    let created = rt
        .block_on(subagent_workspace(
            json!({"action": "create", "id": "sa1", "goal": "test", "git_worktree": false}),
            &state,
        ))
        .unwrap();
    assert!(created.contains("sa1"));
    assert!(rt
        .block_on(subagent_workspace(
            json!({"action": "write", "id": "sa1", "path": "sub/out.txt", "content": "ok"}),
            &state,
        ))
        .is_ok());
    let sa1_dir = state.agents_dir().join("sa1");
    let denied = crate::test_env::with_env(
        &[
            ("HERMES_HOME", Some(&sa1_dir)),
            ("REFORMED_AGENT_HOME", None),
        ],
        || {
            rt.block_on(subagent_workspace(
                json!({"action": "write", "id": "sa1", "path": ".env", "content": "SECRET=1"}),
                &state,
            ))
        },
    );
    assert!(denied.is_err());
    assert!(rt
        .block_on(subagent_workspace(
            json!({"action": "remove", "id": "sa1"}),
            &state,
        ))
        .is_ok());
    // Removing again when workspace no longer exists errors on missing manifest.json.
    assert!(rt
        .block_on(subagent_workspace(
            json!({"action": "remove", "id": "sa1"}),
            &state,
        ))
        .is_err());

    // collect_text_files skips non-text files and stops at max.
    let text_dir = tmp.path().join("text_scan");
    fs::create_dir_all(&text_dir).unwrap();
    fs::write(text_dir.join("a.rs"), "fn a() {}\n").unwrap();
    fs::write(text_dir.join("b.bin"), [0u8, 1, 2, 3]).unwrap();
    let collected = collect_text_files(&text_dir, 10);
    assert_eq!(collected.len(), 1);
    assert!(collected[0].ends_with("a.rs"));

    // subagent remove with git_worktree=true on non-worktree dir -> non-zero exit (1973-1975).
    let fake_wt = state.agents_dir().join("sa_wt");
    fs::create_dir_all(&fake_wt).unwrap();
    let wt_manifest = SubagentManifest {
        id: "sa_wt".into(),
        goal: "g".into(),
        path: fake_wt.clone(),
        branch: Some("subagent/sa_wt".into()),
        git_worktree: true,
        created_at: hermes_core::time::now_rfc3339(),
        status: "active".into(),
    };
    write_subagent_manifest(&wt_manifest).unwrap();
    assert!(rt
        .block_on(subagent_workspace(
            json!({"action": "remove", "id": "sa_wt"}),
            &state,
        ))
        .is_err());

    // Empty PATH triggers missing node (2151-2153) and git spawn errors (1876-1877, 1970-1971).
    let empty_path = tmp.path().join("empty_bin");
    fs::create_dir_all(&empty_path).unwrap();
    let kernel = KernelSession {
        session: "k1".into(),
        language: "javascript".into(),
        snippets: Vec::new(),
        updated_at: String::new(),
    };
    crate::test_env::with_env(&[("PATH", Some(&empty_path))], || {
        assert!(rt
            .block_on(run_js_kernel(&state, &kernel, "1+1", 5))
            .is_err());
        assert!(rt
            .block_on(subagent_workspace(
                json!({"action": "create", "id": "sa_nogit", "goal": "g", "git_worktree": true}),
                &state,
            ))
            .is_err());
        assert!(rt
            .block_on(subagent_workspace(
                json!({"action": "remove", "id": "sa_wt"}),
                &state,
            ))
            .is_err());
    });
}
