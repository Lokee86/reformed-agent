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
