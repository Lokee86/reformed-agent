use super::*;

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
            "UPDATE reliquary_capture_events SET import_id = 'fixture-staged' WHERE event = ?1",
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
    let capture_terminal: bool = db
        .query_row(
            "SELECT terminal FROM reliquary_capture_events WHERE event = ?1",
            [&event.turn],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !capture_terminal,
        "a failed withdrawal must roll back the outbox edit"
    );
    db.execute_batch("DROP TRIGGER deny_reliquary_removal;")
        .unwrap();
    let undo = rewind().unwrap();
    assert!(undo.is_some());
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
