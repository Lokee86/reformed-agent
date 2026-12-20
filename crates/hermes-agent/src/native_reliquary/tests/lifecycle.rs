use super::*;

#[test]
fn native_reliquary_capture_rejects_rebinding_and_omits_inline_media() {
    let home = tempfile::tempdir().unwrap();
    SessionPersistence::new(home.path()).ensure_db().unwrap();
    let db = capture::connection(home.path()).unwrap();
    let mut source = hermes_core::NativeMemoryCapture {
        profile: "fixture".into(),
        scope: "local".into(),
        source_session: "conversation".into(),
        turn: "turn-1".into(),
        rel: [1; 16],
        phy: [2; 16],
        user_index: 2,
        captured_at_ns: 1,
        retention: None,
    };
    let save = |rows: &[Message], source: &hermes_core::NativeMemoryCapture| {
        capture::commit(&db, "host", rows, source)
    };
    let user = Message::user("data:text/plain;BASE64,QUJD");
    assert!(save(std::slice::from_ref(&user), &source)
        .unwrap_err()
        .to_string()
        .contains("source is missing"));
    source.user_index = 0;
    assert!(save(&[Message::assistant("orphan")], &source)
        .unwrap_err()
        .to_string()
        .contains("user message"));
    save(std::slice::from_ref(&user), &source).unwrap();
    let rows = [
        user,
        Message::assistant_with_tool_calls(
            None,
            vec![hermes_core::ToolCall {
                id: "image".into(),
                function: hermes_core::FunctionCall {
                    name: "read".into(),
                    arguments: json!({"data": "data:image/png; base64,REVG"}).to_string(),
                },
                extra_content: None,
            }],
        ),
        Message::tool_result("image", "data:image/png;base64,R0hJ"),
        Message::assistant("plain reply"),
    ];
    save(&rows, &source).unwrap();
    save(&rows, &source).unwrap();
    let payload: String = db
        .query_row("SELECT payload FROM reliquary_capture_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(payload.contains("plain reply"));
    assert_eq!(payload.matches("[inline data omitted]").count(), 3);
    assert!(!payload.to_ascii_lowercase().contains("base64"));
    assert!(save(
        &[Message::user("new"), Message::assistant("reply")],
        &source
    )
    .unwrap_err()
    .to_string()
    .contains("duplicate memory turn"));
    source.scope = "different".into();
    assert!(save(&rows, &source)
        .unwrap_err()
        .to_string()
        .contains("capture binding changed"));
}

#[tokio::test]
async fn native_reliquary_withdraws_unstarted_deleted_session_without_model_routes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let profile = Profile::load(home, true).unwrap().unwrap();
    let provider = Arc::new(ScriptedChat::default());
    let config = AgentConfig {
        hermes_home: Some(home.to_string_lossy().into_owned()),
        session_id: Some("offline-session".into()),
        model: "fixture".into(),
        skip_context_files: true,
        ..Default::default()
    };
    let agent = AgentLoop::new(config, Arc::new(ToolRegistry::new()), provider)
        .with_native_reliquary_caller(Caller::Local);
    let output = agent
        .run(vec![Message::user("Queued only.")], None)
        .await
        .unwrap();
    let memory = output.native_memory.as_ref().unwrap();
    let sessions = SessionPersistence::new(home);
    sessions
        .persist_agent_result("offline-session", &output, Some("fixture"), Some("cli"))
        .unwrap();
    capture::drain(&profile).unwrap();
    let db = capture::connection(home).unwrap();
    let queued = || {
        db.query_row(
            "SELECT started, terminal, complete FROM reliquary_capture_events WHERE event = ?1",
            [&memory.turn],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(queued(), (false, false, false));

    let original: String = db
        .query_row(
            "SELECT payload FROM reliquary_capture_events WHERE event = ?1",
            [&memory.turn],
            |row| row.get(0),
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&original).unwrap();
    assert!(original.contains("Queued only."));
    for (field, wrong, diagnostic) in [
        ("profile", "different-profile", "different profile"),
        ("scope", "gateway:unbound", "original owners"),
    ] {
        let mut changed = payload.clone();
        changed[field] = json!(wrong);
        db.execute(
            "UPDATE reliquary_capture_events SET payload = ?1 WHERE event = ?2",
            rusqlite::params![changed.to_string(), &memory.turn],
        )
        .unwrap();
        let error = capture::drain(&profile).unwrap_err().to_string();
        assert!(error.contains(diagnostic), "{error}");
        assert_eq!(queued(), (false, false, false));
    }
    db.execute(
        "UPDATE reliquary_capture_events SET payload = ?1 WHERE event = ?2",
        rusqlite::params![original, &memory.turn],
    )
    .unwrap();

    {
        // Reproduce an interrupted outbox handoff without launching inference. The
        // lock stops its background consumer while the receipt state is inspected.
        let _writer = profile.writer.lock().unwrap();
        let owner = profile.admit(&Caller::Local).unwrap().rel;
        db.execute(
            "UPDATE reliquary_capture_events SET started = 1, import_id = 'fixture-staged'
             WHERE event = ?1",
            [&memory.turn],
        )
        .unwrap();
        assert!(capture::can_retry(&profile, owner, "fixture-staged").unwrap());
        assert!(!capture::can_retry(&profile, owner, "foreign-receipt").unwrap());

        let tx = db.unchecked_transaction().unwrap();
        capture::note_removal(&tx, "offline-session", None).unwrap();
        assert!(capture::fenced(&tx, [owner]).unwrap());
        tx.rollback().unwrap();
        assert!(capture::can_retry(&profile, owner, "fixture-staged").unwrap());
        db.execute(
            "UPDATE reliquary_capture_events SET started = 0 WHERE event = ?1",
            [&memory.turn],
        )
        .unwrap();
        assert!(!capture::can_retry(&profile, owner, "fixture-staged").unwrap());
        assert!(sessions.delete_session("offline-session").unwrap());
        assert!(capture::fenced(&db, [owner]).unwrap());
        assert!(super::super::archive_tree(home)
            .unwrap_err()
            .to_string()
            .contains("Archive access is unavailable"));
        assert!(!capture::can_retry(&profile, owner, "fixture-staged").unwrap());
        std::fs::write(home.join(".memory_disabled"), []).unwrap();
    }
    capture::drain(&profile).unwrap();
    assert_eq!(queued(), (false, true, true));
    let payload: String = db
        .query_row(
            "SELECT payload FROM reliquary_capture_events WHERE event = ?1",
            [&memory.turn],
            |row| row.get(0),
        )
        .unwrap();
    assert!(payload.is_empty(), "deleted turn retained a local copy");
    let removal_done = db
        .query_row(
            "SELECT complete FROM reliquary_capture_events WHERE is_removal = 1",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap();
    assert!(removal_done);
    assert!(!sessions.delete_session("offline-session").unwrap());
}

#[tokio::test]
async fn native_reliquary_paused_removal_waits_for_resume() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .unwrap()
        .unwrap();
    let owner = profile.admit(&Caller::Local).unwrap();
    let agent = AgentLoop::new(
        AgentConfig {
            hermes_home: Some(home.to_string_lossy().into_owned()),
            session_id: Some("paused".into()),
            model: "fixture".into(),
            skip_context_files: true,
            ..Default::default()
        },
        Arc::new(ToolRegistry::new()),
        Arc::new(ScriptedChat::default()),
    )
    .with_native_reliquary_caller(Caller::Local);
    let output = agent
        .run(vec![Message::user("A staged turn.")], None)
        .await
        .unwrap();
    super::super::control(home, "pause", None).unwrap();
    let sessions = SessionPersistence::new(home);
    sessions
        .persist_agent_result("paused", &output, None, Some("cli"))
        .unwrap();
    capture::drain(&profile).unwrap();
    let db = capture::connection(home).unwrap();
    let import: String = db
        .query_row(
            "SELECT import_id FROM reliquary_capture_events WHERE is_removal = 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let state = || {
        owner
            .instance
            .native_import_status(owner.rel, &import)
            .unwrap()
            .unwrap()
            .state
    };
    let staged = state();
    // A capture worker can hold a write reservation whilst deletion starts.
    // A deferred read cannot upgrade its lock in that case.
    let writer =
        rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)
            .unwrap();
    let (done, wait) = std::sync::mpsc::channel();
    let deletion = std::thread::spawn(move || {
        let result = sessions.delete_session("paused");
        done.send(()).unwrap();
        result
    });
    let _ = wait.recv_timeout(std::time::Duration::from_millis(200));
    writer.commit().unwrap();
    assert!(deletion.join().unwrap().unwrap());
    capture::drain(&profile).unwrap();
    assert!(capture::fenced(&db, [owner.rel]).unwrap());
    assert_eq!(state(), staged, "removal bypassed the processing pause");
    // Core can hold the open import for an exact operator retry. The fence must
    // prevent reads without trapping that import ahead of the withdrawal.
    assert!(capture::can_retry(&profile, owner.rel, &import).unwrap());
    assert!(!capture::can_retry(&profile, owner.rel, "another-import").unwrap());
    let mut target = reliquary_memory::ImportRetryTarget {
        import_id: import.clone(),
        episode_id: reliquary_memory::EpisodeId([0; 32]),
        work_revision: 0,
    };
    super::super::commands::check_retry_source(&profile, &owner, &target).unwrap();
    // Source availability alone does not authorise a stale episode or revision.
    let stale = serde_json::to_string(&target).unwrap();
    let error = super::super::control(home, "retry", Some(&stale)).unwrap_err();
    assert!(error.to_string().contains("revision is stale"), "{error}");
    assert_eq!(state(), staged);
    target.import_id = "another-import".into();
    let error = super::super::commands::check_retry_source(&profile, &owner, &target).unwrap_err();
    assert_eq!(
        error.kind(),
        reliquary_memory::ProductErrorKind::Unavailable
    );
    assert!(super::super::archive_tree(home).is_err());
    super::super::control(home, "resume", None).unwrap();
    capture::drain(&profile).unwrap();
    assert!(!capture::fenced(&db, [owner.rel]).unwrap());
    assert!(!capture::can_retry(&profile, owner.rel, &import).unwrap());
}

#[tokio::test]
async fn native_reliquary_copied_turns_extend_one_source_and_resume_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let mut profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .unwrap()
        .unwrap();
    let config = AgentConfig {
        hermes_home: Some(home.to_string_lossy().into_owned()),
        session_id: Some("continued".into()),
        model: "fixture".into(),
        skip_context_files: true,
        ..Default::default()
    };
    let agent = AgentLoop::new(
        config,
        Arc::new(ToolRegistry::new()),
        Arc::new(ScriptedChat::default()),
    )
    .with_native_reliquary_caller(Caller::Local);
    let sessions = SessionPersistence::new(home);
    let db = capture::connection(home).unwrap();
    let mut history = Vec::new();
    let mut previous = None;
    let mut first_branch = None;
    for question in ["Remember the first turn.", "Extend that memory."] {
        history.push(Message::user(question));
        let result = agent.run(history, None).await.unwrap();
        let event = result.native_memory.as_ref().unwrap();
        sessions
            .persist_agent_result("continued", &result, None, Some("cli"))
            .unwrap();
        capture::drain(&profile).unwrap();
        let receipt = || {
            db.query_row(
                "SELECT source, head, import_id FROM reliquary_capture_events
             JOIN reliquary_capture_sources USING (source) WHERE event = ?1 AND complete = 1",
                [&event.turn],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap()
        };
        let (source, head, import) = receipt();
        let branches = super::super::archive_tree(home).unwrap();
        assert_eq!(branches["items"].as_array().unwrap().len(), 1);
        if let Some((prior, digest)) = previous {
            assert_eq!(source, prior);
            assert_ne!(head, digest);
            assert_ne!(first_branch.as_ref(), Some(&branches["items"][0]));
        } else {
            first_branch = Some(branches["items"][0].clone());
        }
        let closed = Arc::downgrade(&profile);
        drop(profile);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while closed.strong_count() != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("capture worker released the archive");
        // Core committed the import, but the process exited before the host marked it complete.
        db.execute(
            "UPDATE reliquary_capture_events SET complete = 0 WHERE event = ?1",
            [&event.turn],
        )
        .unwrap();
        profile = Profile::load_with_runtime(home, true, Some(runtime()))
            .unwrap()
            .unwrap();
        capture::drain(&profile).unwrap();
        assert_eq!(receipt(), (source.clone(), head.clone(), import));
        assert_eq!(super::super::archive_tree(home).unwrap(), branches);
        previous = Some((source, head));
        history = result.messages;
    }
    let owners = profile.admit(&Caller::Local).unwrap();
    let empty = rusqlite::Connection::open_in_memory().unwrap();
    assert!(!capture::fenced(&empty, [owners.rel]).unwrap());
    assert!(sessions
        .rewind_active_user_turns_matching_gateway("continued", 2, Some("Extend that memory."), 1)
        .unwrap()
        .is_some());
    capture::drain(&profile).unwrap();
    // A rewind gets its own receipt. The original branch and its leaf must survive.
    let restored = super::super::archive_tree(home).unwrap();
    assert_eq!(restored["items"], json!([first_branch.unwrap()]));
    assert!(!capture::fenced(&db, [owners.rel]).unwrap());
}

#[tokio::test]
async fn native_reliquary_saves_and_withdraws_copied_turns() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .expect("mount enrolled pair")
        .unwrap();
    let provider = Arc::new(ScriptedChat {
        first_tool: Some("create_memory"),
        ..Default::default()
    });
    let config = AgentConfig {
        hermes_home: Some(home.to_string_lossy().into_owned()),
        session_id: Some("disposable-session".into()),
        model: "fixture".into(),
        skip_context_files: true,
        ..Default::default()
    };
    let agent = AgentLoop::new(config, Arc::new(ToolRegistry::new()), provider.clone())
        .with_native_reliquary_caller(Caller::Local);
    let persistence = SessionPersistence::new(home);
    let prompt = Message::user("Remember that I prefer concise answers.");
    let first = agent.run(vec![prompt], None).await.unwrap();
    assert!(
        first.finished_naturally,
        "unfinished scripted turn {:?}",
        first.messages
    );
    let event = first.native_memory.as_ref().unwrap_or_else(|| {
        panic!(
            "foreground native binding missing: {:?}, first request tools: {:?}",
            first.messages,
            provider.requests.lock().unwrap()[0].1
        );
    });
    let owners = profile.admit(&Caller::Local).unwrap();
    assert_eq!(event.rel, owners.rel.as_bytes());
    assert_eq!(event.phy, owners.phy.as_bytes());
    {
        let requests = provider.requests.lock().unwrap();
        assert!(requests[0]
            .1
            .iter()
            .any(|tool| tool.name == "memory_context_retrieval"));
        assert!(!requests[0].1.iter().any(|tool| tool.name == "archive_read"));
    }
    super::super::control(home, "pause", None).unwrap();
    persistence
        .persist_agent_result("disposable-session", &first, Some("fixture"), Some("cli"))
        .unwrap();
    let db = capture::connection(home).unwrap();
    let staged_id = || {
        db.query_row(
            "SELECT import_id FROM reliquary_capture_events WHERE event = ?1",
            [&event.turn],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap()
    };
    capture::drain(&profile).unwrap();
    let import = staged_id().expect("durable Core import id");
    let staged_during_pause = owners
        .instance
        .native_import_status(owners.rel, &import)
        .unwrap()
        .unwrap();
    assert_ne!(
        staged_during_pause.state,
        reliquary_memory::NativeImportState::Completed,
        "pausing must block processing, not lose the staged turn"
    );
    super::super::control(home, "resume", None).unwrap();
    let request = event
        .retention
        .as_ref()
        .expect("a pending PHY retention request");
    let read_receipt = |scope: &super::super::profile::Scope| {
        scope
            .instance
            .memory_retention_status(scope.rel, request.request, None)
            .unwrap()
    };
    let first_receipt = read_receipt(&owners);
    assert!(
        matches!(&first_receipt,
            Some(reliquary_memory::MemoryRetentionStatus::Saved { memory }) if memory.owner == event.phy
        ),
        "{first_receipt:?}"
    );
    persistence
        .persist_agent_result("disposable-session", &first, Some("fixture"), Some("cli"))
        .unwrap();
    capture::drain(&profile).unwrap();
    assert_eq!(read_receipt(&owners), first_receipt);

    assert_eq!(
        owners
            .instance
            .native_import_status(owners.rel, &import)
            .unwrap()
            .unwrap()
            .state,
        reliquary_memory::NativeImportState::Completed
    );
    drop(owners);
    drop(profile);
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .unwrap()
        .unwrap();
    capture::drain(&profile).unwrap();
    assert_eq!(staged_id().as_deref(), Some(import.as_str()));
    let owners = profile.admit(&Caller::Local).unwrap();
    assert_eq!(event.rel, owners.rel.as_bytes());
    assert_eq!(event.phy, owners.phy.as_bytes());

    let second = agent
        .run_stream(vec![Message::user("A second synthetic turn.")], None, None)
        .await
        .unwrap();
    assert!(second.native_memory.is_some());
    for (count, expected) in [
        (2, Some("Remember that I prefer concise answers.")),
        (1, Some("a different user turn")),
        (1, None),
    ] {
        assert!(persistence
            .rewind_active_user_turns_matching_gateway("disposable-session", count, expected, 1)
            .unwrap()
            .is_none());
    }
    let rewind = || {
        persistence.rewind_active_user_turns_matching_gateway(
            "disposable-session",
            1,
            Some("Remember that I prefer concise answers."),
            1,
        )
    };
    db.execute_batch(
        "CREATE TRIGGER deny_reliquary_removal
         BEFORE INSERT ON reliquary_capture_events WHEN NEW.is_removal = 1
         BEGIN SELECT RAISE(ABORT, 'test outbox failure'); END;",
    )
    .unwrap();
    assert!(rewind()
        .unwrap_err()
        .to_string()
        .contains("test outbox failure"));
    let preserved: bool = db
        .query_row(
            "SELECT terminal = 0 AND payload <> '' FROM reliquary_capture_events WHERE event = ?1",
            [&event.turn],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        preserved,
        "a failed withdrawal must roll back the outbox edit"
    );
    db.execute_batch("DROP TRIGGER deny_reliquary_removal;")
        .unwrap();
    let registration = home.join("reliquary.json");
    let saved_registration = std::fs::read(&registration).unwrap();
    std::fs::remove_file(&registration).unwrap();
    assert!(capture::owns_gateway_session(home, "disposable-session").unwrap());
    assert!(!capture::owns_gateway_session(home, "other-session").unwrap());
    std::fs::write(&registration, saved_registration).unwrap();
    let disabled = home.join(".memory_disabled");
    std::fs::write(&disabled, []).unwrap();
    {
        let _writer = profile.writer.lock().unwrap();
        assert!(rewind().unwrap().is_some());
        assert!(capture::fenced(&db, [owners.rel]).unwrap());
    }
    std::fs::remove_file(&disabled).unwrap();
    capture::drain(&profile).unwrap();
    let (removed, applied): (bool, bool) = db
        .query_row(
            "SELECT
            (SELECT terminal FROM reliquary_capture_events WHERE event = ?1),
            EXISTS(SELECT 1 FROM reliquary_capture_events WHERE is_removal = 1 AND complete = 1)",
            [&event.turn],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(removed && applied);
    let retained: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM reliquary_capture_events WHERE terminal = 1 AND payload <> ''",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, 0, "rewound turns retained local copies");
}

#[tokio::test]
async fn native_reliquary_captures_only_finished_authorized_replies() {
    use super::super::turn::{admitted_run, selected};
    use hermes_core::AgentResult;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    for (caller, session, natural, interrupted, has_reply, expect_admission, expect_capture) in [
        (
            Caller::Ineligible,
            Some("normal"),
            true,
            false,
            true,
            false,
            false,
        ),
        (Caller::Local, None, true, false, true, false, false),
        (
            Caller::Local,
            Some("normal"),
            false,
            false,
            true,
            true,
            false,
        ),
        (Caller::Local, Some("normal"), true, true, true, true, false),
        (
            Caller::Local,
            Some("normal"),
            true,
            false,
            false,
            true,
            false,
        ),
        (Caller::Local, Some("normal"), true, false, true, true, true),
    ] {
        let result = admitted_run(
            home,
            session,
            caller,
            Some("original prompt".into()),
            (0, false),
            async {
                assert_eq!(selected(), expect_admission);
                let mut messages = vec![Message::user("normalized prompt")];
                if has_reply {
                    messages.push(Message::assistant("completed reply"));
                }
                Ok(AgentResult {
                    messages,
                    finished_naturally: natural,
                    interrupted,
                    ..Default::default()
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(result.native_memory.is_some(), expect_capture);
        if let Some(capture) = result.native_memory {
            assert_eq!(
                capture.user_index, 0,
                "use the last real user turn after normalization"
            );
        }
    }

    let marker = home.join(".memory_disabled");
    let result = admitted_run(
        home,
        Some("normal"),
        Caller::Local,
        Some("prompt".into()),
        (0, false),
        async {
            assert!(selected());
            std::fs::write(&marker, []).unwrap();
            Ok(AgentResult {
                messages: vec![Message::user("prompt"), Message::assistant("reply")],
                finished_naturally: true,
                ..Default::default()
            })
        },
    )
    .await
    .unwrap();
    assert!(result.native_memory.is_none());

    std::fs::remove_file(marker).unwrap();
    std::fs::write(home.join("reliquary.json"), b"invalid profile JSON").unwrap();
    let result = admitted_run(
        home,
        Some("normal"),
        Caller::Local,
        Some("prompt".into()),
        (0, false),
        async {
            assert!(!selected());
            Ok(AgentResult::default())
        },
    )
    .await
    .unwrap();
    assert!(result.native_memory.is_none());
}
