use super::SessionPersistence;
use hermes_core::AgentError;
use rusqlite::Connection;

#[test]
fn database_health_reports_only_the_first_three_integrity_errors() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    let database = Connection::open(persistence.db_path()).unwrap();
    database
        .execute_batch(
            "CREATE TABLE sessions (title TEXT CHECK (title <> ''));
             PRAGMA ignore_check_constraints = ON;
             INSERT INTO sessions VALUES (''), (''), (''), ('');
             PRAGMA ignore_check_constraints = OFF;",
        )
        .unwrap();

    let error = persistence.db_health_error().expect("invalid session rows");
    assert_eq!(
        error.split("; ").collect::<Vec<_>>(),
        ["CHECK constraint failed in sessions"; 3]
    );
}

#[test]
fn compression_lookup_terminates_on_cycles_without_changing_the_starting_session() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    let links = [
        ("cedar", "pine"),
        ("elm", "cedar"),
        ("pine", "elm"),
        ("self", "self"),
    ];
    for (session, _) in links {
        persistence
            .persist_session(session, &[], None, None, None, None)
            .unwrap();
    }
    let database = Connection::open(persistence.db_path()).unwrap();
    for (session, parent) in links {
        database
            .execute(
                "UPDATE sessions SET parent_session_id = ?2, end_reason = 'compression' WHERE id = ?1",
                [session, parent],
            )
            .unwrap();
    }

    for (session, _) in links {
        assert_eq!(
            persistence.resolve_resume_session_id(session).unwrap(),
            session
        );
    }
}

#[test]
fn compression_lookup_reports_unreadable_database_content() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    let contents = b"Legacy session export with no SQLite header";
    std::fs::write(persistence.db_path(), contents).unwrap();

    assert!(matches!(
        persistence.resolve_resume_session_id("session"),
        Err(AgentError::Io(message)) if message.starts_with("Failed to prepare compression-tip query:")
    ));
    assert_eq!(std::fs::read(persistence.db_path()).unwrap(), contents);
}

#[test]
fn compression_lookup_preserves_an_unreadable_legacy_candidate() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    for id in ["original", "continuation"] {
        persistence
            .persist_session(id, &[], None, None, None, None)
            .unwrap();
    }
    let database = Connection::open(persistence.db_path()).unwrap();
    database
        .execute(
            "UPDATE sessions SET end_reason = 'compression' WHERE id = 'original'",
            [],
        )
        .unwrap();
    let metadata = b"legacy model metadata";
    database
        .execute(
            "UPDATE sessions SET parent_session_id = 'original', model_config = ?1
             WHERE id = 'continuation'",
            [metadata.as_slice()],
        )
        .unwrap();

    let result = persistence.resolve_resume_session_id("original");
    assert!(matches!(
        result,
        Err(AgentError::Io(message)) if message.starts_with("Failed to read compression-tip candidate:")
    ));
    let stored: Vec<u8> = database
        .query_row(
            "SELECT model_config FROM sessions WHERE id = 'continuation'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored.as_slice(), metadata.as_slice());
}

#[test]
fn absent_session_database_is_not_created_by_metadata_queries_or_updates() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());

    assert_eq!(persistence.get_session_model("session").unwrap(), None);
    assert!(!persistence
        .update_session_model("session", "model")
        .unwrap());
    assert!(!persistence
        .update_session_lineage("session", None, None, None, None)
        .unwrap());
    assert_eq!(
        persistence.get_compression_tip("  session  ").unwrap(),
        "session"
    );
    assert!(persistence
        .list_recent_user_messages("session", 1)
        .unwrap()
        .is_empty());
    assert_eq!(persistence.restore_rewound_since("session", 1).unwrap(), 0);
    assert!(!persistence.db_path().exists());
}

#[test]
fn an_empty_database_has_no_session_metadata_or_continuation() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    let database = Connection::open(persistence.db_path()).unwrap();

    assert_eq!(persistence.get_session_model("session").unwrap(), None);
    assert!(!persistence
        .update_session_model("session", "model")
        .unwrap());
    assert!(matches!(
        persistence.update_session_lineage("session", None, None, None, None),
        Err(AgentError::Io(message)) if message.starts_with("Failed to update session lineage:")
    ));
    assert_eq!(
        persistence.get_compression_tip("session").unwrap(),
        "session"
    );

    let tables = database
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
}

#[test]
fn legacy_session_schema_preserves_rows_when_metadata_columns_are_unavailable() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    let database = Connection::open(persistence.db_path()).unwrap();
    database
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, note TEXT NOT NULL);
             CREATE TABLE messages (session_id TEXT NOT NULL, created_at TEXT NOT NULL);
             INSERT INTO sessions VALUES ('session', 'keep this record');",
        )
        .unwrap();

    assert!(matches!(
        persistence.get_session_model("session"),
        Err(AgentError::Io(message)) if message.starts_with("Failed to prepare session model query:")
    ));
    assert!(matches!(
        persistence.update_session_model("session", "model"),
        Err(AgentError::Io(message)) if message.starts_with("Failed to update session model:")
    ));
    assert!(matches!(
        persistence.update_session_lineage("session", None, None, None, None),
        Err(AgentError::Io(message)) if message.starts_with("Failed to update session lineage:")
    ));
    assert_eq!(
        persistence.get_compression_tip("session").unwrap(),
        "session"
    );

    let note: String = database
        .query_row(
            "SELECT note FROM sessions WHERE id = 'session'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(note, "keep this record");
}

#[test]
fn titles_are_neither_read_nor_written_without_a_session_id_or_database() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());

    assert!(!persistence.update_session_title("  ", "title").unwrap());
    assert!(!persistence
        .update_session_title("session", "title")
        .unwrap());
    assert_eq!(persistence.get_session_title(" ").unwrap(), None);
    assert_eq!(persistence.get_session_title("session").unwrap(), None);
    assert!(!persistence.db_path().exists());
}

#[test]
fn a_database_without_a_sessions_table_has_no_titles_to_set() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    let database = Connection::open(persistence.db_path()).unwrap();
    assert!(persistence.db_path().exists());

    assert!(!persistence
        .update_session_title("session", "title")
        .unwrap());
    assert_eq!(persistence.get_session_title("session").unwrap(), None);

    let tables = database
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
}

#[test]
fn a_sessions_table_without_a_title_column_reports_the_failure() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    Connection::open(persistence.db_path())
        .unwrap()
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY);
             INSERT INTO sessions VALUES ('session');",
        )
        .unwrap();

    assert!(matches!(
        persistence.update_session_title("session", "title"),
        Err(AgentError::Io(message)) if message.starts_with("Failed to update session title:")
    ));
    assert!(matches!(
        persistence.get_session_title("session"),
        Err(AgentError::Io(message)) if message.starts_with("Failed to read session title:")
    ));
}

#[test]
fn a_set_title_reads_back_and_a_blank_or_absent_one_reads_as_none() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    let database = Connection::open(persistence.db_path()).unwrap();
    database
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, updated_at TEXT);
             INSERT INTO sessions VALUES ('session', NULL, NULL);",
        )
        .unwrap();

    assert_eq!(persistence.get_session_title("session").unwrap(), None);
    assert!(persistence.update_session_title("session", "Plan").unwrap());
    assert_eq!(
        persistence.get_session_title("session").unwrap().as_deref(),
        Some("Plan")
    );
    let updated_at: Option<String> = database
        .query_row(
            "SELECT updated_at FROM sessions WHERE id = 'session'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(updated_at.is_some());

    assert!(persistence.update_session_title("session", " \t").unwrap());
    assert_eq!(persistence.get_session_title("session").unwrap(), None);

    assert!(!persistence.update_session_title("other", "Plan").unwrap());
    assert_eq!(persistence.get_session_title("other").unwrap(), None);
}

#[test]
fn session_io_handles_blank_inputs_unknown_roles_and_corrupt_columns() {
    let directory = tempfile::tempdir().unwrap();
    let persistence = SessionPersistence::new(directory.path());
    assert!(!persistence.update_session_model("", "m").unwrap());
    assert!(!persistence.update_session_model("s", "   ").unwrap());

    persistence
        .persist_session(
            "s",
            &[hermes_core::Message::user("hi")],
            Some("model-a"),
            None,
            Some("sys"),
            None,
        )
        .unwrap();
    assert_eq!(persistence.get_session_model("absent").unwrap(), None);

    let db = Connection::open(persistence.db_path()).unwrap();
    db.execute("UPDATE sessions SET model = X'ff' WHERE id = 's'", [])
        .unwrap();
    assert!(persistence.get_session_model("s").is_err());

    db.execute(
        "UPDATE sessions SET system_prompt = X'ff' WHERE id = 's'",
        [],
    )
    .unwrap();
    assert!(persistence.get_system_prompt("s").is_err());

    db.execute(
        "UPDATE messages SET content = X'ff' WHERE session_id = 's' AND role = 'user'",
        [],
    )
    .unwrap();
    assert!(persistence.rewind_active_user_turns("s", 1).is_err());
    assert!(persistence.list_recent_user_messages("s", 5).is_err());

    db.execute(
        "UPDATE messages SET content = 'ok', role = 'custom_role' WHERE session_id = 's'",
        [],
    )
    .unwrap();
    let loaded = persistence.load_session("s").unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].role, hermes_core::MessageRole::User);
}
