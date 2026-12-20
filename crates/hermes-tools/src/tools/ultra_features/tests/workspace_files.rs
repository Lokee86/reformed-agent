#[tokio::test]
async fn subagent_workspace_artifacts_are_addressable() {
    let tmp = tempfile::tempdir().unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    let created = subagent_workspace(
        json!({"action":"create","id":"worker/one","goal":"check docs"}),
        &state,
    )
    .await
    .unwrap();
    assert!(created.contains("worker-one"));
    subagent_workspace(
        json!({"action":"write","id":"worker/one","path":"result.md","content":"ok"}),
        &state,
    )
    .await
    .unwrap();
    assert_eq!(
        read_agent_resource("worker-one/result.md", &state).unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn subagent_remove_deletes_only_its_own_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    let victim = tmp.path().join("victim");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("keep.txt"), "x").unwrap();
    subagent_workspace(json!({"action":"create","id":"one"}), &state)
        .await
        .unwrap();
    // The write action reaches the manifest, so its path is not to be trusted.
    let planted = json!({"id":"one","goal":"","path":victim,"branch":null,
            "git_worktree":false,"created_at":"","status":"active"});
    subagent_workspace(
        json!({"action":"write","id":"one","path":"manifest.json","content":planted.to_string()}),
        &state,
    )
    .await
    .unwrap();

    subagent_workspace(json!({"action":"remove","id":"one"}), &state)
        .await
        .unwrap();

    assert!(
        victim.join("keep.txt").exists(),
        "remove followed the manifest"
    );
    assert!(!state.agents_dir().join("one").exists());
}

/// Runs `delete` with a Hermes home whose `honcho.json` links to
/// `target(state)`, a regular file the delete would reach, and returns
/// its result with whether the target survived unchanged.
#[cfg(unix)]
fn delete_near_a_linked_store<F, Fut>(
    target: impl Fn(&UltraFeatureState) -> PathBuf,
    delete: F,
) -> (Result<String, ToolError>, bool)
where
    F: FnOnce(UltraFeatureState) -> Fut,
    Fut: std::future::Future<Output = Result<String, ToolError>>,
{
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let profile = tmp.path().join("profile");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&profile).unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    with_env(
        &[
            ("HOME", Some(&home)),
            ("HERMES_HOME", Some(&profile)),
            ("REFORMED_AGENT_HOME", None),
            ("HERMES_WRITE_SAFE_ROOT", None),
        ],
        || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let target = target(&state);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            runtime.block_on(async {
                fs::write(&target, "KEY=1").unwrap();
                std::os::unix::fs::symlink(&target, profile.join("honcho.json")).unwrap();
                let result = delete(state).await;
                let kept = fs::read_to_string(&target).ok().as_deref() == Some("KEY=1");
                (result, kept)
            })
        },
    )
}

#[cfg(unix)]
#[test]
fn subagent_remove_refuses_a_workspace_holding_a_linked_store() {
    let (result, kept) = delete_near_a_linked_store(
        |state| state.agents_dir().join("one/honcho-real.json"),
        |state| async move {
            subagent_workspace(json!({"action":"create","id":"one"}), &state).await?;
            subagent_workspace(json!({"action":"remove","id":"one"}), &state).await
        },
    );
    assert!(result.is_err(), "{result:?}");
    assert!(kept, "the store's target was deleted");
}

#[cfg(unix)]
#[test]
fn kernel_reset_refuses_a_linked_store() {
    let (result, kept) = delete_near_a_linked_store(
        |state| state.kernels_dir().join("default.json"),
        |state| async move { eval_kernel(json!({"action":"reset"}), &state).await },
    );
    assert!(result.is_err(), "{result:?}");
    assert!(kept, "the store's target was deleted");
}

/// Runs `check` with a Hermes home at `<tmp>/profile`, a home at
/// `<tmp>/home` and a fresh state, on a runtime of its own.
#[cfg(unix)]
fn with_hermes_home<F, Fut>(check: F)
where
    F: FnOnce(UltraFeatureState, PathBuf) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let profile = tmp.path().join("profile");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&profile).unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    with_env(
        &[
            ("HOME", Some(&home)),
            ("HERMES_HOME", Some(&profile)),
            ("REFORMED_AGENT_HOME", None),
            ("HERMES_WRITE_SAFE_ROOT", None),
        ],
        || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(check(state, profile.clone()))
        },
    );
}

#[cfg(unix)]
#[test]
fn subagent_files_are_not_written_or_read_through_a_link_out_of_the_workspace() {
    with_hermes_home(|state, profile| async move {
        subagent_workspace(json!({"action":"create","id":"x"}), &state)
            .await
            .unwrap();
        fs::write(profile.join(".env"), "KEY=1").unwrap();
        // As a committed `hh -> ../../..` lands in a worktree workspace.
        std::os::unix::fs::symlink(&profile, state.agents_dir().join("x/hh")).unwrap();

        let write = subagent_workspace(
            json!({"action":"write","id":"x","path":"hh/mem0.json","content":"{}"}),
            &state,
        )
        .await;
        assert!(write.is_err(), "{write:?}");
        assert!(!profile.join("mem0.json").exists());
        let read =
            subagent_workspace(json!({"action":"read","id":"x","path":"hh/.env"}), &state).await;
        assert!(read.is_err(), "{read:?}");
        assert!(read_agent_resource("x/hh/.env", &state).is_err());
        let search = search_resource(json!({"uri":"agent://x/hh","pattern":"KEY"}), &state).await;
        assert!(
            !search.as_ref().is_ok_and(|found| found.contains("KEY=1")),
            "{search:?}"
        );

        // A plain file in the workspace is still written and read.
        subagent_workspace(
            json!({"action":"write","id":"x","path":"notes/a.txt","content":"hello"}),
            &state,
        )
        .await
        .unwrap();
        let read = subagent_workspace(
            json!({"action":"read","id":"x","path":"notes/a.txt"}),
            &state,
        )
        .await
        .unwrap();
        assert_eq!(read, "hello");
        assert_eq!(
            read_agent_resource("x/notes/a.txt", &state).unwrap(),
            "hello"
        );
    });
}

// The safe root half of this rule is `is_link_target_write_denied`'s own
// test: setting HERMES_WRITE_SAFE_ROOT here would race unlocked tests.
#[tokio::test]
async fn subagent_write_keeps_token_like_code() {
    let tmp = tempfile::tempdir().unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    let code = "token = os.environ[\"SERVICE_TOKEN_NAME\"]\n";
    subagent_workspace(json!({"action":"create","id":"x"}), &state)
        .await
        .unwrap();
    let written = subagent_workspace(
        json!({"action":"write","id":"x","path":"src/app.py","content":code}),
        &state,
    )
    .await;
    assert!(written.is_ok(), "{written:?}");
    assert_eq!(
        fs::read_to_string(state.agents_dir().join("x/src/app.py")).unwrap(),
        code
    );
}

#[cfg(unix)]
#[test]
fn subagent_remove_keeps_a_store_the_workspace_only_links_to() {
    with_hermes_home(|state, profile| async move {
        subagent_workspace(json!({"action":"create","id":"x"}), &state)
            .await
            .unwrap();
        fs::write(profile.join(".env"), "KEY=1").unwrap();
        std::os::unix::fs::symlink(profile.join(".env"), state.agents_dir().join("x/env")).unwrap();

        let removed = subagent_workspace(json!({"action":"remove","id":"x"}), &state).await;

        assert!(removed.is_ok(), "{removed:?}");
        assert!(!state.agents_dir().join("x").exists());
        assert_eq!(fs::read_to_string(profile.join(".env")).unwrap(), "KEY=1");
    });
}

#[cfg(unix)]
#[test]
fn subagent_remove_judges_a_large_workspace_without_judging_each_file() {
    with_hermes_home(|state, _profile| async move {
        subagent_workspace(json!({"action":"create","id":"x"}), &state)
            .await
            .unwrap();
        let build = state.agents_dir().join("x/target");
        fs::create_dir_all(&build).unwrap();
        for index in 0..2000 {
            fs::write(build.join(format!("{index}.o")), "x").unwrap();
        }

        let before = crate::credential_guard::guard_calls();
        subagent_workspace(json!({"action":"remove","id":"x"}), &state)
            .await
            .unwrap();
        let calls = crate::credential_guard::guard_calls() - before;

        assert!(!state.agents_dir().join("x").exists());
        assert!(calls < 20, "{calls} path judgements for 2000 files");
    });
}
