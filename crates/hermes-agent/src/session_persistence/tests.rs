use super::*;
use hermes_core::time::rfc3339;
use hermes_core::{FunctionCall, Message, ToolCall};
use jiff::{SignedDuration, Timestamp};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::params;

#[path = "prune_batch_tests.rs"]
mod prune_batch_tests;

fn capture_storage_logs<T>(operation: impl FnOnce() -> T) -> (T, String) {
    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let result = tracing::subscriber::with_default(subscriber, operation);
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    (result, logged)
}

fn mark_session_old(sp: &SessionPersistence, session_id: &str, days_old: i64) {
    let conn = rusqlite::Connection::open(&sp.db_path).expect("open db");
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(24 * days_old));
    conn.execute(
        "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
        params![ts, session_id],
    )
    .expect("update updated_at");
}

fn set_session_lineage(
    sp: &SessionPersistence,
    session_id: &str,
    parent_session_id: Option<&str>,
    end_reason: Option<&str>,
    created_at: &str,
    ended_at: Option<&str>,
) {
    let conn = rusqlite::Connection::open(&sp.db_path).expect("open db");
    conn.execute(
        "UPDATE sessions
         SET parent_session_id = ?1,
             end_reason = ?2,
             created_at = ?3,
             updated_at = ?3,
             ended_at = ?4
         WHERE id = ?5",
        params![
            parent_session_id,
            end_reason,
            created_at,
            ended_at,
            session_id
        ],
    )
    .expect("update session lineage");
}

fn set_session_model_config(sp: &SessionPersistence, session_id: &str, model_config: &str) {
    let conn = rusqlite::Connection::open(&sp.db_path).expect("open db");
    conn.execute(
        "UPDATE sessions SET model_config = ?1 WHERE id = ?2",
        params![model_config, session_id],
    )
    .expect("update model config");
}

fn set_session_platform(sp: &SessionPersistence, session_id: &str, platform: &str) {
    let conn = rusqlite::Connection::open(&sp.db_path).expect("open db");
    conn.execute(
        "UPDATE sessions SET platform = ?1 WHERE id = ?2",
        params![platform, session_id],
    )
    .expect("update platform");
}

fn set_message_created_at(sp: &SessionPersistence, session_id: &str, created_at: &str) {
    let conn = rusqlite::Connection::open(&sp.db_path).expect("open db");
    conn.execute(
        "UPDATE messages SET created_at = ?1 WHERE session_id = ?2",
        params![created_at, session_id],
    )
    .expect("update message timestamp");
}

fn grow_sessions_wal(sp: &SessionPersistence) -> (rusqlite::Connection, std::path::PathBuf, u64) {
    sp.ensure_db().unwrap();
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    conn.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS wal_growth (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payload TEXT NOT NULL
        )",
        [],
    )
    .unwrap();

    let payload = "x".repeat(64 * 1024);
    let tx = conn.unchecked_transaction().unwrap();
    for _ in 0..96 {
        tx.execute(
            "INSERT INTO wal_growth (payload) VALUES (?1)",
            params![&payload],
        )
        .unwrap();
    }
    tx.commit().unwrap();

    let wal_path = std::path::PathBuf::from(format!("{}-wal", sp.db_path.display()));
    let wal_len = std::fs::metadata(&wal_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    assert!(
        wal_len > 0,
        "test setup should create a non-empty sessions.db-wal sidecar"
    );
    (conn, wal_path, wal_len)
}

fn wal_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn fts_match_rows(sp: &SessionPersistence, query: &str) -> Vec<(i64, String)> {
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    if !SessionPersistence::fts_table_exists(&conn).unwrap() {
        return Vec::new();
    }
    let mut stmt = conn
        .prepare(
            "SELECT rowid, snippet(messages_fts, 0, '[', ']', '...', 8)
             FROM messages_fts
             WHERE messages_fts MATCH ?1
             ORDER BY rowid",
        )
        .unwrap();
    stmt.query_map(params![query], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn persist_searchable_session(sp: &SessionPersistence) {
    let messages = vec![
        Message::user("hello world"),
        Message::assistant("reply about pizza"),
        Message::user("second turn"),
        Message::assistant("more pizza details"),
    ];
    sp.persist_session("schema-repair", &messages, Some("gpt-4o"), None, None, None)
        .unwrap();
    assert_eq!(fts_match_rows(sp, "pizza").len(), 2);
}

fn corrupt_duplicate_fts_schema(sp: &SessionPersistence) {
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    conn.execute_batch("PRAGMA writable_schema=ON").unwrap();
    conn.execute(
        "INSERT INTO sqlite_master (type, name, tbl_name, rootpage, sql)
         SELECT type, name, tbl_name, rootpage, sql
         FROM sqlite_master
         WHERE name = 'messages_fts'",
        [],
    )
    .unwrap();
    let _ = conn.execute_batch("PRAGMA writable_schema=OFF");
    drop(conn);
}

#[test]
fn malformed_schema_error_classifier_matches_expected_sqlite_messages() {
    assert!(SessionPersistence::is_malformed_db_error_message(
        "malformed database schema (messages_fts) - table messages_fts already exists"
    ));
    assert!(SessionPersistence::is_malformed_db_error_message(
        "database disk image is malformed"
    ));
    assert!(!SessionPersistence::is_malformed_db_error_message(
        "database is locked"
    ));
}

#[test]
fn duplicate_fts_schema_makes_first_statement_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    persist_searchable_session(&sp);
    corrupt_duplicate_fts_schema(&sp);

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let err = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
        .unwrap_err();
    assert!(SessionPersistence::is_malformed_sqlite_error(&err));
}

#[test]
fn repair_reports_missing_database_and_preserves_bytes_of_unreadable_database() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    let missing = store.repair_malformed_schema(true);
    assert!(!missing.repaired);
    assert!(missing.strategy.is_none());
    assert!(missing.backup_path.is_none());
    assert!(missing.error.unwrap().contains("does not exist"));
    assert!(!store.db_path().exists());

    let original = b"Unreadable local session database fixture\n";
    std::fs::write(store.db_path(), original).unwrap();
    assert!(store.db_health_error().unwrap().contains("not a database"));

    let repair = store.repair_malformed_schema(true);
    assert!(!repair.repaired);
    assert!(repair.strategy.is_none());
    assert!(repair.error.unwrap().contains("not a database"));
    let backup = repair
        .backup_path
        .expect("preserve a copy on repair failure");
    assert_eq!(backup.parent(), Some(home.path()));
    assert_ne!(backup, store.db_path());
    assert_eq!(std::fs::read(backup).unwrap(), original);
    assert_eq!(std::fs::read(store.db_path()).unwrap(), original);
}

#[test]
fn repair_malformed_schema_preserves_sessions_messages_and_search() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    persist_searchable_session(&sp);
    corrupt_duplicate_fts_schema(&sp);

    let report = sp.repair_malformed_schema(true);
    assert!(report.repaired, "{report:?}");
    assert_eq!(report.strategy.as_deref(), Some("dedup_schema"));
    assert!(report.backup_path.as_ref().is_some_and(|p| p.exists()));
    assert!(sp.db_health_error().is_none());

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let session_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    let message_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(session_count, 1);
    assert_eq!(message_count, 4);
    drop(conn);
    assert_eq!(fts_match_rows(&sp, "pizza").len(), 2);
}

#[test]
fn ensure_db_auto_heals_duplicate_fts_schema_once() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    persist_searchable_session(&sp);
    corrupt_duplicate_fts_schema(&sp);

    sp.ensure_db().unwrap();
    assert!(sp.db_health_error().is_none());
    assert_eq!(fts_match_rows(&sp, "pizza").len(), 2);
}

#[test]
fn drop_fts_repair_rebuilds_search_from_canonical_messages() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    persist_searchable_session(&sp);
    let conn = rusqlite::Connection::open(sp.db_path()).unwrap();
    conn.execute_batch(
        "PRAGMA writable_schema=ON;
         UPDATE sqlite_schema SET sql = 'CREATE VIRTUAL TABLE messages_fts USING'
             WHERE name = 'messages_fts';",
    )
    .unwrap();
    drop(conn);

    let repair = sp.repair_malformed_schema(false);
    assert!(repair.repaired, "{repair:?}");
    assert_eq!(repair.strategy.as_deref(), Some("drop_fts_rebuild"));
    assert!(repair.backup_path.is_none());
    assert!(sp.db_health_error().is_none());
    assert_eq!(fts_match_rows(&sp, "pizza").len(), 2);
}

#[test]
fn automatic_repair_backs_up_unrecoverable_schema_and_attempts_it_once() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    persist_searchable_session(&sp);
    let conn = rusqlite::Connection::open(sp.db_path()).unwrap();
    conn.execute_batch(
        "PRAGMA writable_schema=ON;
         UPDATE sqlite_schema SET sql = 'CREATE TABLE sessions(' WHERE name = 'sessions';",
    )
    .unwrap();
    drop(conn);
    let original = std::fs::read(sp.db_path()).unwrap();

    let err = sp.ensure_db().unwrap_err().to_string();
    assert!(
        err.contains("sessions db malformed and repair failed"),
        "{err}"
    );
    let backups = || {
        std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".malformed-backup-")
            })
            .map(|entry| entry.path())
    };
    let mut first_backups = backups();
    let backup = first_backups
        .next()
        .expect("automatic repair must make a backup");
    assert!(first_backups.next().is_none());
    drop(first_backups);
    assert_eq!(std::fs::read(&backup).unwrap(), original);
    std::fs::remove_file(&backup).unwrap();

    let err = sp.ensure_db().unwrap_err().to_string();
    assert!(SessionPersistence::is_malformed_db_error_message(&err));
    assert!(!err.contains("repair failed"), "{err}");
    assert!(backups().next().is_none());
}

#[test]
fn unrepairable_sessions_db_fails_safely_with_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    std::fs::create_dir_all(tmp.path()).unwrap();
    std::fs::write(
        &sp.db_path,
        b"SQLite format 3\0not actually a valid database",
    )
    .unwrap();

    let report = sp.repair_malformed_schema(true);
    assert!(!report.repaired);
    assert!(report.error.as_deref().is_some_and(|e| !e.is_empty()));
    assert!(report.backup_path.as_ref().is_some_and(|p| p.exists()));
}

#[test]
fn ensure_db_reports_filesystem_obstructions() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("blocked-home");
    std::fs::write(&file, "fixture").unwrap();
    let blocked_home = SessionPersistence::new(&file);
    assert!(matches!(
        blocked_home.ensure_db(),
        Err(AgentError::Io(message)) if message.starts_with("Failed to create db directory:")
    ));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fixture");

    let blocked_db = SessionPersistence::new(home.path());
    std::fs::create_dir(blocked_db.db_path()).unwrap();
    assert!(matches!(
        blocked_db.ensure_db(),
        Err(AgentError::Io(message)) if message.starts_with("Failed to open sessions db:")
    ));
    assert!(blocked_db.db_path().is_dir());
}

#[test]
fn session_schema_migrations_report_read_only_errors() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (id TEXT PRIMARY KEY);
         INSERT INTO sessions VALUES ('fixture');
         PRAGMA query_only = ON;",
    )
    .unwrap();

    for (column, result) in [
        (
            "title",
            SessionPersistence::ensure_text_column(&conn, "sessions", "title"),
        ),
        (
            "spent_usd",
            SessionPersistence::ensure_numeric_column(&conn, "sessions", "spent_usd", "REAL"),
        ),
    ] {
        assert!(matches!(
            result,
            Err(AgentError::Io(message))
                if message.starts_with(&format!("Failed to migrate sessions.{column}:"))
        ));
    }
    let id: String = conn
        .query_row("SELECT id FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(id, "fixture");
    let columns: u32 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sessions')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(columns, 1);
}

#[test]
fn sessions_backup_keeps_the_database_and_readable_sidecar() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let (missing, logged) =
        capture_storage_logs(|| SessionPersistence::backup_db_file(sp.db_path()));
    assert!(missing.is_none());
    assert!(logged.contains("could not back up malformed sessions db"));

    let sidecar = |db: &std::path::Path, suffix: &str| {
        let mut name = db.file_name().unwrap().to_os_string();
        name.push(suffix);
        db.with_file_name(name)
    };
    let db_contents = b"fixture database bytes";
    let wal_contents = b"fixture journal bytes";
    let wal = sidecar(sp.db_path(), "-wal");
    let shm = sidecar(sp.db_path(), "-shm");
    std::fs::write(sp.db_path(), db_contents).unwrap();
    std::fs::write(&wal, wal_contents).unwrap();
    std::fs::create_dir(&shm).unwrap();

    let (backup, logged) =
        capture_storage_logs(|| SessionPersistence::backup_db_file(sp.db_path()));
    let backup = backup.unwrap();
    assert!(logged.contains("could not back up sessions db sidecar"));
    assert!(logged.contains(&shm.display().to_string()));
    assert_eq!(backup.parent(), Some(tmp.path()));
    assert_ne!(backup.as_path(), sp.db_path());
    assert_eq!(std::fs::read(&backup).unwrap(), db_contents);
    assert_eq!(
        std::fs::read(sidecar(&backup, "-wal")).unwrap(),
        wal_contents
    );
    assert_eq!(std::fs::read(sp.db_path()).unwrap(), db_contents);
    assert_eq!(std::fs::read(wal).unwrap(), wal_contents);
    assert!(shm.is_dir());
}

#[test]
fn test_persist_and_load_session() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());

    let mut assistant = Message::assistant("Hi there!");
    assistant.reasoning_content = Some("provider scratchpad".to_string());
    let messages = vec![
        Message::system("You are helpful"),
        Message::user("Hello"),
        assistant,
    ];

    sp.persist_session(
        "test-session-1",
        &messages,
        Some("gpt-4o"),
        None,
        Some("Test"),
        Some("cached system blob"),
    )
    .unwrap();

    assert_eq!(
        sp.get_system_prompt("test-session-1").unwrap().as_deref(),
        Some("cached system blob")
    );

    let loaded = sp.load_session("test-session-1").unwrap();
    assert_eq!(loaded.len(), 3);
    assert_eq!(loaded[0].role, MessageRole::System);
    assert_eq!(loaded[1].content.as_deref(), Some("Hello"));
    assert_eq!(loaded[2].content.as_deref(), Some("Hi there!"));
    assert_eq!(
        loaded[2].reasoning_content.as_deref(),
        Some("provider scratchpad")
    );
}

#[test]
fn test_persist_and_load_tool_result_name() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![Message::tool_result_with_name(
        "call_terminal",
        "terminal",
        "stdout",
    )];

    sp.persist_session("tool-name-session", &messages, None, None, None, None)
        .unwrap();

    let loaded = sp.load_session("tool-name-session").unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].role, MessageRole::Tool);
    assert_eq!(loaded[0].tool_call_id.as_deref(), Some("call_terminal"));
    assert_eq!(loaded[0].name.as_deref(), Some("terminal"));
    assert_eq!(loaded[0].content.as_deref(), Some("stdout"));
}

#[test]
fn test_migrates_reasoning_content_column_for_legacy_db() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("sessions.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            model TEXT,
            platform TEXT DEFAULT 'cli',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            title TEXT,
            message_count INTEGER DEFAULT 0
        );
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            role TEXT NOT NULL,
            content TEXT,
            tool_call_id TEXT,
            tool_calls TEXT,
            created_at TEXT NOT NULL
        );",
    )
    .unwrap();
    drop(conn);

    let sp = SessionPersistence::new(tmp.path());
    let mut assistant = Message::assistant("legacy");
    assistant.reasoning_content = Some("legacy-think".to_string());
    sp.persist_session("legacy-migrate", &[assistant], None, None, None, None)
        .unwrap();

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let mut sessions_stmt = conn
        .prepare("PRAGMA table_info(sessions)")
        .expect("sessions pragma prepare");
    let session_cols = sessions_stmt
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    for column in [
        "system_prompt",
        "parent_session_id",
        "model_config",
        "end_reason",
        "ended_at",
    ] {
        assert!(
            session_cols.iter().any(|name| name == column),
            "missing migrated sessions.{column}"
        );
    }
    let mut stmt = conn
        .prepare("PRAGMA table_info(messages)")
        .expect("pragma prepare");
    let message_cols = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(message_cols.iter().any(|name| name == "reasoning_content"));
    assert!(message_cols.iter().any(|name| name == "name"));

    let loaded = sp.load_session("legacy-migrate").unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].reasoning_content.as_deref(), Some("legacy-think"));
}

#[test]
fn test_save_session_log() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());

    let messages = [
        Message::system("Use an arithmetic tool."),
        Message::user("What is 2+2?"),
        Message::assistant_with_tool_calls(
            None,
            vec![ToolCall {
                id: "sum-1".into(),
                function: FunctionCall {
                    name: "sum".into(),
                    arguments: r#"{"a":2,"b":2}"#.into(),
                },
                extra_content: None,
            }],
        ),
        Message::tool_result("sum-1", "4"),
    ];

    let path = sp
        .save_session_log("log-test", &messages, Some("gpt-4o"))
        .unwrap();

    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.starts_with("# Session: log-test\n\nModel: gpt-4o\n"));
    assert!(content.contains("### 🔧 System\n\nUse an arithmetic tool."));
    assert!(content.contains("### 👤 User\n\nWhat is 2+2?"));
    assert!(content.contains(concat!(
        "### 🤖 Assistant\n\n**Tool call:** ",
        "`sum({\"a\":2,\"b\":2})`\n\n### 🔨 Tool\n\n4",
    )));
}

#[test]
fn test_save_trajectory() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());

    let messages = vec![
        Message::user("Build a website"),
        Message::assistant("Sure, I'll help with that."),
    ];

    let path = sp
        .save_trajectory("traj-test", &messages, "Build a website", true)
        .unwrap();

    assert!(path.exists());
    let content = std::fs::read_to_string(&path).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
    assert_eq!(parsed["completed"], true);
    assert_eq!(parsed["user_query"], "Build a website");
}

#[test]
fn test_load_nonexistent_session() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.ensure_db().unwrap();

    let loaded = sp.load_session("nonexistent").unwrap();
    assert!(loaded.is_empty());
}

#[test]
fn test_persist_replaces_messages() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());

    let messages1 = vec![Message::user("First")];
    sp.persist_session("replace-test", &messages1, None, None, None, None)
        .unwrap();

    let messages2 = vec![
        Message::user("First"),
        Message::assistant("Response"),
        Message::user("Second"),
    ];
    sp.persist_session("replace-test", &messages2, None, None, None, None)
        .unwrap();

    let loaded = sp.load_session("replace-test").unwrap();
    assert_eq!(loaded.len(), 3);
}

#[test]
fn failed_persist_keeps_the_previous_row_transcript_and_search() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let first = vec![Message::user("heron"), Message::assistant("willow")];
    sp.persist_session("rollback-test", &first, None, None, None, None)
        .unwrap();

    // Fail the second message insert of the next write.
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON messages WHEN NEW.content = 'boom'
         BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
    )
    .unwrap();
    let second = vec![
        Message::user("kingfisher"),
        Message::assistant("boom"),
        Message::user("mill"),
    ];
    sp.persist_session("rollback-test", &second, None, None, None, None)
        .expect_err("forced insert failure");
    conn.execute_batch("DROP TRIGGER fail_insert").unwrap();

    let loaded = sp.load_session("rollback-test").unwrap();
    let contents: Vec<_> = loaded.iter().map(|m| m.content.as_deref()).collect();
    assert_eq!(contents, [Some("heron"), Some("willow")]);
    let count: i64 = conn
        .query_row(
            "SELECT message_count FROM sessions WHERE id = 'rollback-test'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(fts_match_rows(&sp, "willow").len(), 1);
    assert!(fts_match_rows(&sp, "kingfisher").is_empty());
}

fn lineage_row(
    sp: &SessionPersistence,
    session_id: &str,
) -> (Option<String>, Option<String>, String, Option<String>) {
    rusqlite::Connection::open(&sp.db_path)
        .unwrap()
        .query_row(
            "SELECT parent_session_id, end_reason, created_at, model_config
             FROM sessions WHERE id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
}

fn fts_hit_sessions(sp: &SessionPersistence, query: &str) -> Vec<String> {
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let mut stmt = conn
        .prepare("SELECT session_id FROM messages_fts WHERE messages_fts MATCH ?1 ORDER BY rowid")
        .unwrap();
    stmt.query_map([query], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

#[test]
fn compressed_turns_stay_searchable_and_resume_follows_the_session() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let before = vec![
        Message::user("where did the heron nest"),
        Message::assistant("under the willow bridge"),
        Message::user("and the kingfisher"),
    ];
    sp.persist_session("live", &before[..2], Some("m"), None, None, None)
        .unwrap();
    // A branch of "origin": the marker belongs at the root of its chain.
    let started = "2026-11-01T00:00:00+00:00";
    set_session_lineage(&sp, "live", Some("origin"), None, started, None);
    let marker = r#"{"_branched_from":"origin"}"#;
    set_session_model_config(&sp, "live", marker);

    let after = vec![
        Message::system("summary"),
        Message::user("and the kingfisher"),
        Message::assistant("beside the old mill"),
    ];
    sp.persist_session_after_compression(
        "live",
        std::slice::from_ref(&before),
        &after,
        Some("m"),
        None,
        None,
    )
    .unwrap();

    let contents = |id: &str| -> Vec<Option<String>> {
        sp.load_session(id)
            .unwrap()
            .into_iter()
            .map(|m| m.content)
            .collect()
    };
    let expected = |messages: &[Message]| -> Vec<Option<String>> {
        messages.iter().map(|m| m.content.clone()).collect()
    };
    assert_eq!(contents("live"), expected(&after));
    let hits = fts_hit_sessions(&sp, "willow");
    assert_eq!(hits.len(), 1, "the replaced turn stays indexed once");
    let parent = hits[0].clone();
    assert_ne!(parent, "live");
    assert_eq!(contents(&parent), expected(&before));
    assert_eq!(
        lineage_row(&sp, &parent),
        (
            Some("origin".to_string()),
            Some("compression".to_string()),
            started.to_string(),
            Some(marker.to_string()),
        )
    );
    assert_eq!(
        lineage_row(&sp, "live"),
        (Some(parent.clone()), None, started.to_string(), None)
    );
    assert_eq!(sp.resolve_resume_session_id(&parent).unwrap(), "live");
}

#[test]
fn gateway_runs_keep_compressed_turns_searchable_and_the_system_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let result = AgentResult {
        messages: vec![
            Message::system("be brief"),
            Message::user("[Conversation summary] a heron"),
            Message::user("and the kingfisher"),
        ],
        native_memory: None,
        compressed_transcripts: vec![vec![
            Message::system("be brief"),
            Message::user("where did the heron nest"),
            Message::assistant("under the willow bridge"),
        ]],
        ..AgentResult::default()
    };

    sp.persist_agent_result("live", &result, Some("m"), Some("telegram"))
        .unwrap();

    let hits = fts_hit_sessions(&sp, "willow");
    assert_eq!(hits.len(), 1, "the replaced turn stays indexed");
    assert_ne!(hits[0], "live");
    assert_eq!(sp.resolve_resume_session_id(&hits[0]).unwrap(), "live");
    assert_eq!(sp.load_session("live").unwrap().len(), 3);
    assert_eq!(
        sp.get_system_prompt("live").unwrap().as_deref(),
        Some("be brief")
    );
}

#[test]
fn gateway_results_save_only_under_a_session_key() {
    let tmp = tempfile::tempdir().unwrap();
    let home = format!(" {} ", tmp.path().display());
    let sp = SessionPersistence::new(tmp.path());
    let result = AgentResult {
        messages: vec![Message::user("heron")],
        ..AgentResult::default()
    };

    persist_gateway_result(Some(&home), " ", &result, "m", "telegram");
    assert!(!sp.db_path.exists(), "a blank session key saves nothing");

    persist_gateway_result(Some(&home), "live", &result, "m", "telegram");
    assert_eq!(sp.load_session("live").unwrap(), result.messages);
}

#[test]
fn gateway_results_that_fail_to_save_are_logged() {
    let tmp = tempfile::tempdir().unwrap();
    // A file where the home folder should be, so the save cannot open its database.
    let home = tmp.path().join("home");
    std::fs::write(&home, "not a folder").unwrap();
    let result = AgentResult {
        messages: vec![Message::user("heron")],
        ..AgentResult::default()
    };
    let (_, logged) = capture_storage_logs(|| {
        persist_gateway_result(home.to_str(), "chat-42", &result, "m", "telegram");
    });

    assert!(
        logged.contains("WARN") && logged.contains("failed to save a telegram session"),
        "the failed save is logged: {logged:?}"
    );
    assert!(
        !logged.contains("chat-42"),
        "the session key stays out of the log"
    );
}

#[test]
fn pruning_keeps_compressed_turns_whilst_their_session_is_active() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let first = vec![Message::user("heron"), Message::assistant("willow")];
    let second = vec![Message::system("summary one"), Message::user("kingfisher")];
    let after = vec![Message::system("summary two"), Message::user("otter")];
    sp.persist_session_after_compression("live", &[first, second], &after, None, None, None)
        .unwrap();
    let older = fts_hit_sessions(&sp, "willow").remove(0);
    let newer = fts_hit_sessions(&sp, "kingfisher").remove(0);
    let rows = || -> i64 {
        rusqlite::Connection::open(&sp.db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap()
    };

    mark_session_old(&sp, &older, 40);
    mark_session_old(&sp, &newer, 40);
    assert_eq!(sp.prune_sessions(30).unwrap(), 0);
    assert_eq!(rows(), 3);
    assert_eq!(fts_hit_sessions(&sp, "willow"), [older]);

    mark_session_old(&sp, "live", 40);
    assert_eq!(sp.prune_sessions(30).unwrap(), 3);
    assert_eq!(rows(), 0);
}

#[test]
fn pruning_an_old_parent_unlinks_its_recent_child() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![Message::user("heron"), Message::assistant("willow")];
    sp.persist_session("old-parent", &messages, None, None, None, None)
        .unwrap();
    sp.persist_session("recent-child", &messages, None, None, None, None)
        .unwrap();
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    conn.execute(
        "UPDATE sessions SET parent_session_id = 'old-parent' WHERE id = 'recent-child'",
        [],
    )
    .unwrap();
    mark_session_old(&sp, "old-parent", 40);

    assert_eq!(sp.prune_sessions(30).unwrap(), 1);
    let parent: Option<String> = conn
        .query_row(
            "SELECT parent_session_id FROM sessions WHERE id = 'recent-child'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parent, None);
}

#[test]
fn compressions_in_one_save_chain_oldest_first() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let first = vec![Message::user("heron"), Message::assistant("willow")];
    let second = vec![
        Message::system("summary one"),
        Message::user("kingfisher"),
        Message::assistant("mill"),
    ];
    let after = vec![Message::system("summary two"), Message::user("otter")];
    sp.persist_session_after_compression("live", &[first, second], &after, None, None, None)
        .unwrap();

    let older = fts_hit_sessions(&sp, "willow").remove(0);
    let newer = fts_hit_sessions(&sp, "kingfisher").remove(0);
    assert_eq!(lineage_row(&sp, &older).0, None);
    assert_eq!(lineage_row(&sp, &newer).0.as_deref(), Some(older.as_str()));
    assert_eq!(lineage_row(&sp, "live").0.as_deref(), Some(newer.as_str()));
    assert_eq!(sp.resolve_resume_session_id(&older).unwrap(), "live");
}

#[test]
fn failed_compressed_save_keeps_the_previous_session() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let first = vec![Message::user("heron"), Message::assistant("willow")];
    sp.persist_session("live", &first, None, None, None, None)
        .unwrap();

    // Fail while storing the replaced turns, after the session's own upsert.
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON messages WHEN NEW.content = 'boom'
         BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
    )
    .unwrap();
    let replaced = vec![Message::user("heron"), Message::assistant("boom")];
    let after = vec![Message::system("summary"), Message::user("otter")];
    sp.persist_session_after_compression("live", &[replaced], &after, None, None, None)
        .expect_err("forced insert failure");
    conn.execute_batch("DROP TRIGGER fail_insert").unwrap();

    let loaded = sp.load_session("live").unwrap();
    let contents: Vec<_> = loaded.iter().map(|m| m.content.as_deref()).collect();
    assert_eq!(contents, [Some("heron"), Some("willow")]);
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(lineage_row(&sp, "live").0, None);
    assert!(fts_hit_sessions(&sp, "otter").is_empty());
}

#[test]
fn test_persist_session_updates_existing_model() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![Message::user("hello")];

    sp.persist_session(
        "model-update",
        &messages,
        Some("openai:gpt-4o"),
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    sp.persist_session(
        "model-update",
        &messages,
        Some("nous:hermes-4"),
        Some("cli"),
        None,
        None,
    )
    .unwrap();

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let model: String = conn
        .query_row(
            "SELECT model FROM sessions WHERE id='model-update'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(model, "nous:hermes-4");
}

#[test]
fn resolve_resume_session_id_follows_compression_tip_with_nonempty_parent() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "root",
        &[Message::user("pre-compression turn")],
        None,
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    sp.persist_session(
        "cont",
        &[Message::assistant("post-compression reply")],
        None,
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let root_created = rfc3339(base);
    let root_ended = rfc3339(base + SignedDuration::from_secs(10));
    let cont_created = rfc3339(base + SignedDuration::from_secs(20));
    set_session_lineage(
        &sp,
        "root",
        None,
        Some("compression"),
        &root_created,
        Some(&root_ended),
    );
    set_session_lineage(&sp, "cont", Some("root"), None, &cont_created, None);

    assert_eq!(sp.resolve_resume_session_id("root").unwrap(), "cont");
}

#[test]
fn resolve_resume_session_id_ignores_non_compression_branch_child() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "root",
        &[Message::user("parent turn")],
        None,
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    sp.persist_session(
        "branch",
        &[Message::assistant("delegated work")],
        None,
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let root_created = rfc3339(base);
    let branch_created = rfc3339(base + SignedDuration::from_secs(20));
    set_session_lineage(&sp, "root", None, None, &root_created, None);
    set_session_lineage(&sp, "branch", Some("root"), None, &branch_created, None);

    assert_eq!(sp.resolve_resume_session_id("root").unwrap(), "root");
}

#[test]
fn resolve_resume_session_id_follows_child_created_before_parent_end() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "root",
        &[Message::user("parent turn")],
        None,
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    sp.persist_session(
        "early",
        &[Message::assistant("older branch")],
        None,
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let root_created = rfc3339(base);
    let root_ended = rfc3339(base + SignedDuration::from_secs(30));
    let early_created = rfc3339(base + SignedDuration::from_secs(10));
    set_session_lineage(
        &sp,
        "root",
        None,
        Some("compression"),
        &root_created,
        Some(&root_ended),
    );
    set_session_lineage(&sp, "early", Some("root"), None, &early_created, None);

    assert_eq!(sp.resolve_resume_session_id("root").unwrap(), "early");
}

#[test]
fn resolve_resume_session_id_prefers_live_race_continuation_over_closed_stale_sibling() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    for (id, content) in [
        ("root", "parent turn"),
        ("real", "real continuation"),
        ("stale", "stale websocket sibling"),
    ] {
        sp.persist_session(
            id,
            &[Message::assistant(content)],
            None,
            Some("cli"),
            None,
            None,
        )
        .unwrap();
    }
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let root_created = rfc3339(base);
    let real_created = rfc3339(base + SignedDuration::from_secs(10));
    let root_ended = rfc3339(base + SignedDuration::from_secs(30));
    let stale_created = rfc3339(base + SignedDuration::from_secs(40));
    let stale_ended = rfc3339(base + SignedDuration::from_secs(50));
    let real_message_at = rfc3339(base + SignedDuration::from_secs(60));
    let stale_message_at = rfc3339(base + SignedDuration::from_secs(70));
    set_session_lineage(
        &sp,
        "root",
        None,
        Some("compression"),
        &root_created,
        Some(&root_ended),
    );
    set_session_lineage(&sp, "real", Some("root"), None, &real_created, None);
    set_session_lineage(
        &sp,
        "stale",
        Some("root"),
        None,
        &stale_created,
        Some(&stale_ended),
    );
    set_message_created_at(&sp, "real", &real_message_at);
    set_message_created_at(&sp, "stale", &stale_message_at);

    assert_eq!(sp.resolve_resume_session_id("root").unwrap(), "real");
}

#[test]
fn resolve_resume_session_id_excludes_branch_delegate_and_tool_children() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    for id in ["root", "branch", "delegate", "tool", "cont"] {
        sp.persist_session(
            id,
            &[Message::assistant(format!("{id} message"))],
            None,
            Some("cli"),
            None,
            None,
        )
        .unwrap();
    }
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let root_created = rfc3339(base);
    let root_ended = rfc3339(base + SignedDuration::from_secs(10));
    set_session_lineage(
        &sp,
        "root",
        None,
        Some("compression"),
        &root_created,
        Some(&root_ended),
    );
    for (offset, id) in [(20, "cont"), (30, "branch"), (40, "delegate"), (50, "tool")] {
        let created = rfc3339(base + SignedDuration::from_secs(offset));
        set_session_lineage(&sp, id, Some("root"), None, &created, None);
        let msg_created = rfc3339(base + SignedDuration::from_secs(offset + 100));
        set_message_created_at(&sp, id, &msg_created);
    }
    set_session_model_config(&sp, "branch", r#"{"_branched_from":"root"}"#);
    set_session_model_config(&sp, "delegate", r#"{"_delegate_from":"root"}"#);
    set_session_platform(&sp, "tool", "tool");

    assert_eq!(sp.resolve_resume_session_id("root").unwrap(), "cont");
}

#[test]
fn resolve_resume_session_id_walks_compression_chain_to_latest_tip() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    for id in ["root", "mid", "tip"] {
        sp.persist_session(
            id,
            &[Message::assistant(format!("{id} message"))],
            None,
            Some("cli"),
            None,
            None,
        )
        .unwrap();
    }
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let root_created = rfc3339(base);
    let root_ended = rfc3339(base + SignedDuration::from_secs(10));
    let mid_created = rfc3339(base + SignedDuration::from_secs(20));
    let mid_ended = rfc3339(base + SignedDuration::from_secs(30));
    let tip_created = rfc3339(base + SignedDuration::from_secs(40));
    set_session_lineage(
        &sp,
        "root",
        None,
        Some("compression"),
        &root_created,
        Some(&root_ended),
    );
    set_session_lineage(
        &sp,
        "mid",
        Some("root"),
        Some("compression"),
        &mid_created,
        Some(&mid_ended),
    );
    set_session_lineage(&sp, "tip", Some("mid"), None, &tip_created, None);

    assert_eq!(sp.resolve_resume_session_id("root").unwrap(), "tip");
}

#[test]
fn delete_session_removes_rows_search_entries_and_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = [Message::user("remember the falcon")];
    for id in ["gone", "kept", "branch"] {
        sp.persist_session(id, &messages, Some("gpt-4o"), Some("cli"), None, None)
            .unwrap();
    }
    set_session_lineage(
        &sp,
        "branch",
        Some("gone"),
        None,
        &hermes_core::time::now_rfc3339(),
        None,
    );
    std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
    let transcript = tmp.path().join("sessions").join("gone.jsonl");
    std::fs::write(&transcript, "{}\n").unwrap();

    assert!(sp.delete_session("gone").unwrap());

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
    assert_eq!(count("SELECT COUNT(*) FROM sessions WHERE id = 'gone'"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM messages WHERE session_id = 'gone'"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM messages_fts WHERE session_id = 'gone'"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM messages WHERE session_id = 'kept'"),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM messages_fts WHERE session_id = 'kept'"),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM sessions WHERE id = 'branch' AND parent_session_id IS NULL"),
        1
    );
    assert!(!transcript.exists());
    assert!(!sp.delete_session("gone").unwrap());
    assert!(sp.delete_session("../gone").is_err());
}

/// Archives one tool result for each session; returns the archive folder.
fn archive_a_result_for(home: &Path, sessions: &[&str]) -> PathBuf {
    use crate::context::tool_result_prune::{prune_tool_results, PRUNED_SUBDIR};
    let archives = home.join(PRUNED_SUBDIR);
    for session in sessions {
        let mut history = vec![
            Message::user("show"),
            Message::tool_result("c1", "x".repeat(9_000)),
        ];
        history.extend((0..20).map(|i| Message::assistant(format!("a{i}"))));
        let len = history.len();
        assert_eq!(
            prune_tool_results(&mut history, len, &archives, session, 0).pruned,
            1
        );
    }
    archives
}

fn archive_names(archives: &Path) -> Vec<String> {
    std::fs::read_dir(archives)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn delete_session_removes_the_sessions_tool_result_archives() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let archives = archive_a_result_for(tmp.path(), &["gone", "kept"]);

    sp.delete_session("gone").unwrap();

    let left = archive_names(&archives);
    assert_eq!(left.len(), 1);
    assert!(left[0].starts_with("kept."), "{left:?}");
}

#[test]
fn pruning_old_sessions_removes_their_tool_result_archives() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    for session in ["old", "recent"] {
        sp.persist_session(session, &[Message::user("hi")], None, None, None, None)
            .unwrap();
    }
    let archives = archive_a_result_for(tmp.path(), &["old", "recent"]);
    mark_session_old(&sp, "old", 40);

    assert_eq!(sp.prune_sessions(30).unwrap(), 1);

    let left = archive_names(&archives);
    assert_eq!(left.len(), 1);
    assert!(left[0].starts_with("recent."), "{left:?}");
}

#[test]
fn delete_session_changes_nothing_when_the_store_lacks_the_session() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "child",
        &[Message::user("hi")],
        Some("gpt-4o"),
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    set_session_lineage(
        &sp,
        "child",
        Some("ghost"),
        None,
        &hermes_core::time::now_rfc3339(),
        None,
    );

    assert!(!sp.delete_session("ghost").unwrap());

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let linked: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE id = 'child' AND parent_session_id = 'ghost'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(linked, 1);
}

#[test]
fn delete_session_if_empty_deletes_empty_untitled_row_and_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session("empty", &[], Some("gpt-4o"), Some("cli"), None, None)
        .unwrap();
    std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
    std::fs::write(
        tmp.path().join("sessions").join("empty.json"),
        r#"{"session_info":{"session_id":"empty"},"messages":[]}"#,
    )
    .unwrap();

    assert!(sp.delete_session_if_empty("empty").unwrap());

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE id='empty'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    assert!(!tmp.path().join("sessions").join("empty.json").exists());
}

#[test]
fn delete_session_if_empty_preserves_sessions_with_messages_title_or_children() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "with-message",
        &[Message::user("hello")],
        None,
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    sp.persist_session("titled", &[], None, Some("cli"), Some("Plans"), None)
        .unwrap();
    sp.persist_session("parent", &[], None, Some("cli"), None, None)
        .unwrap();
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let now = hermes_core::time::now_rfc3339();
    conn.execute(
        "INSERT INTO sessions (id, model, platform, created_at, updated_at, parent_session_id)
         VALUES ('child', 'gpt-4o', 'cli', ?1, ?1, 'parent')",
        rusqlite::params![now],
    )
    .unwrap();
    drop(conn);

    assert!(!sp.delete_session_if_empty("with-message").unwrap());
    assert!(!sp.delete_session_if_empty("titled").unwrap());
    assert!(!sp.delete_session_if_empty("parent").unwrap());

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    for kept in ["with-message", "titled", "parent", "child"] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = ?1",
                rusqlite::params![kept],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "{kept} should remain");
    }
}

#[test]
fn delete_session_if_empty_keeps_nonempty_snapshot_file() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session("empty-db", &[], Some("gpt-4o"), Some("cli"), None, None)
        .unwrap();
    let sessions_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let snapshot_path = sessions_dir.join("empty-db.json");
    std::fs::write(
        &snapshot_path,
        r#"{"session_info":{"session_id":"empty-db"},"messages":[{"role":"User","content":"keep"}]}"#,
    )
    .unwrap();

    assert!(sp.delete_session_if_empty("empty-db").unwrap());
    assert!(snapshot_path.exists());
}

#[test]
fn test_update_session_model_only_updates_existing_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![Message::user("hello")];

    assert!(!sp
        .update_session_model("missing-session", "openai:gpt-4o")
        .unwrap());

    sp.persist_session(
        "existing-session",
        &messages,
        Some("openai:gpt-4o"),
        Some("cli"),
        None,
        None,
    )
    .unwrap();
    assert!(sp
        .update_session_model("existing-session", "anthropic:claude-sonnet")
        .unwrap());

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let model: String = conn
        .query_row(
            "SELECT model FROM sessions WHERE id='existing-session'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(model, "anthropic:claude-sonnet");
}

#[test]
fn test_rewind_soft_deletes_n_user_turns_and_loads_only_active_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![
        Message::system("sys"),
        Message::user("question 1"),
        Message::assistant("answer 1"),
        Message::user("question 2"),
        Message::assistant("answer 2"),
        Message::user("question 3"),
        Message::assistant("answer 3"),
    ];
    sp.persist_session("rewind-n", &messages, None, None, None, None)
        .unwrap();

    let recent = sp.list_recent_user_messages("rewind-n", 2).unwrap();
    assert_eq!(
        recent
            .iter()
            .filter_map(|row| row.content.as_deref())
            .collect::<Vec<_>>(),
        vec!["question 3", "question 2"]
    );

    let outcome = sp.rewind_active_user_turns("rewind-n", 2).unwrap().unwrap();
    assert_eq!(outcome.target_content.as_deref(), Some("question 2"));
    assert_eq!(outcome.inactive_count, 4);
    assert_eq!(outcome.active_message_count, 3);
    assert_eq!(outcome.rewind_count, 1);

    let loaded = sp.load_session("rewind-n").unwrap();
    assert_eq!(
        loaded
            .iter()
            .filter_map(|m| m.content.as_deref())
            .collect::<Vec<_>>(),
        vec!["sys", "question 1", "answer 1"]
    );

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let inactive: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id='rewind-n' AND active=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(inactive, 4);
    let rewind_count: i64 = conn
        .query_row(
            "SELECT rewind_count FROM sessions WHERE id='rewind-n'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rewind_count, 1);

    assert_eq!(
        sp.restore_rewound_since("rewind-n", outcome.target_message_id)
            .unwrap(),
        4
    );
    assert_eq!(sp.load_session("rewind-n").unwrap().len(), messages.len());
}

#[test]
fn test_persist_session_preserves_inactive_rewind_audit_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![
        Message::user("keep"),
        Message::assistant("kept"),
        Message::user("rewind me"),
        Message::assistant("rewound"),
    ];
    sp.persist_session("audit-preserve", &messages, None, None, None, None)
        .unwrap();
    sp.rewind_active_user_turns("audit-preserve", 1)
        .unwrap()
        .unwrap();

    sp.persist_session(
        "audit-preserve",
        &[Message::user("keep"), Message::assistant("replacement")],
        None,
        None,
        None,
        None,
    )
    .unwrap();

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let inactive: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id='audit-preserve' AND active=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(inactive, 2);
    assert_eq!(sp.load_session("audit-preserve").unwrap().len(), 2);
}

#[test]
fn test_replacing_messages_clears_old_fts_rows_when_available() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());

    sp.persist_session(
        "fts-replace",
        &[Message::user("needlebefore")],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    sp.persist_session(
        "fts-replace",
        &[Message::user("needleafter")],
        None,
        None,
        None,
        None,
    )
    .unwrap();

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    if SessionPersistence::fts_table_exists(&conn).unwrap() {
        let old_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'needlebefore'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let new_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'needleafter'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_hits, 0);
        assert_eq!(new_hits, 1);
    }
}

#[test]
fn test_fts_unavailable_error_classifier_matches_missing_modules() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let err = conn
        .execute_batch("CREATE VIRTUAL TABLE broken_fts USING definitely_missing_module(content);")
        .expect_err("missing virtual table module should fail");
    assert!(SessionPersistence::is_fts5_unavailable_error(&err));
}

#[test]
fn named_fts_table_reports_unsupported_names_and_malformed_indexes() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    assert!(matches!(
        SessionPersistence::named_fts_table_exists(&conn, "sessions"),
        Err(AgentError::Config(message)) if message.contains("Unsupported FTS table name")
    ));

    conn.execute_batch("CREATE VIEW messages_fts AS SELECT missing_column;")
        .unwrap();
    assert!(matches!(
        SessionPersistence::named_fts_table_exists(&conn, "messages_fts"),
        Err(AgentError::Io(message)) if message.starts_with("Failed to inspect messages_fts")
    ));
}

#[test]
fn optimize_fts_reports_read_only_indexes_and_preserves_search() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE messages_fts USING fts5(content);
         INSERT INTO messages_fts VALUES ('fixture note');
         PRAGMA query_only = ON;",
    )
    .unwrap();

    let (optimized, logged) =
        capture_storage_logs(|| SessionPersistence::optimize_fts_on_conn(&conn));
    assert_eq!(optimized.unwrap(), 0);
    assert!(
        logged.contains("FTS optimize failed for messages_fts"),
        "{logged}"
    );
    let content: String = conn
        .query_row(
            "SELECT content FROM messages_fts WHERE messages_fts MATCH 'fixture'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(content, "fixture note");
}

#[test]
fn test_optimize_fts_returns_existing_index_count() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "opt-count",
        &[Message::user("hello optimized world")],
        None,
        None,
        None,
        None,
    )
    .unwrap();

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let expected = u32::from(SessionPersistence::fts_table_exists(&conn).unwrap());
    assert_eq!(sp.optimize_fts().unwrap(), expected);
}

#[test]
fn test_optimize_fts_preserves_search_rows_and_snippets() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = (0..50)
        .map(|idx| Message::user(format!("needle alpha bravo charlie message {idx}")))
        .collect::<Vec<_>>();
    sp.persist_session("opt-search", &messages, None, None, None, None)
        .unwrap();

    let before = fts_match_rows(&sp, "needle");
    if before.is_empty() {
        assert_eq!(sp.optimize_fts().unwrap(), 0);
        return;
    }

    assert_eq!(sp.optimize_fts().unwrap(), 1);
    let after = fts_match_rows(&sp, "needle");
    assert_eq!(after, before);
    assert!(after
        .iter()
        .all(|(_, snippet)| snippet.contains("[needle]")));
}

#[test]
fn test_optimize_fts_skips_missing_optional_trigram_table() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "opt-missing-trigram",
        &[Message::user("trigram optional")],
        None,
        None,
        None,
        None,
    )
    .unwrap();

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    assert!(!SessionPersistence::named_fts_table_exists(&conn, "messages_fts_trigram").unwrap());
    let expected = u32::from(SessionPersistence::fts_table_exists(&conn).unwrap());
    assert_eq!(sp.optimize_fts().unwrap(), expected);
}

#[test]
fn test_optimize_fts_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "opt-idempotent",
        &[Message::user("repeatable optimize marker")],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let expected = u32::from(SessionPersistence::fts_table_exists(&conn).unwrap());

    assert_eq!(sp.optimize_fts().unwrap(), expected);
    assert_eq!(sp.optimize_fts().unwrap(), expected);
    assert_eq!(sp.load_session("opt-idempotent").unwrap().len(), 1);
    if expected > 0 {
        assert_eq!(fts_match_rows(&sp, "repeatable").len(), 1);
    }
}

#[test]
fn test_vacuum_runs_after_fts_optimize_without_changing_search() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "vacuum-opt",
        &[Message::user("vacuum needle still searchable")],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let before = fts_match_rows(&sp, "needle");

    sp.vacuum().unwrap();

    assert_eq!(fts_match_rows(&sp, "needle"), before);
}

#[test]
fn test_state_meta_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    assert_eq!(sp.get_meta("nope").unwrap(), None);
    sp.set_meta("k1", "v1").unwrap();
    assert_eq!(sp.get_meta("k1").unwrap().as_deref(), Some("v1"));
    sp.set_meta("k1", "v2").unwrap();
    assert_eq!(sp.get_meta("k1").unwrap().as_deref(), Some("v2"));
}

#[test]
fn test_truncate_wal_checkpoint_shrinks_sessions_wal() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let (_conn, wal_path, before) = grow_sessions_wal(&sp);

    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(std::io::sink)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        sp.truncate_wal_checkpoint().unwrap();
    });

    assert_eq!(
        wal_len(&wal_path),
        0,
        "TRUNCATE checkpoint should shrink WAL from {before} bytes"
    );
}

#[test]
fn test_auto_maintenance_truncates_wal_after_meta_write() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let (_conn, wal_path, before) = grow_sessions_wal(&sp);

    let result = sp.maybe_auto_prune_and_vacuum(90, 0, false);

    assert!(!result.skipped);
    assert_eq!(result.pruned, 0);
    assert!(result.error.is_none());
    assert_eq!(
        wal_len(&wal_path),
        0,
        "auto-maintenance should truncate WAL from {before} bytes"
    );
}

#[test]
fn test_auto_maintenance_prunes_and_vacuums() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let old_messages = vec![Message::user("old"), Message::assistant("done")];
    let new_messages = vec![Message::user("fresh"), Message::assistant("ok")];

    sp.persist_session("old-1", &old_messages, None, None, None, None)
        .unwrap();
    sp.persist_session("old-2", &old_messages, None, None, None, None)
        .unwrap();
    sp.persist_session("fresh-1", &new_messages, None, None, None, None)
        .unwrap();
    mark_session_old(&sp, "old-1", 100);
    mark_session_old(&sp, "old-2", 100);

    let result = sp.maybe_auto_prune_and_vacuum(90, 24, true);
    assert!(!result.skipped);
    assert_eq!(result.pruned, 2);
    assert!(result.vacuumed);
    assert!(result.error.is_none());

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining, 1);
}

#[test]
fn auto_maintenance_reports_prune_and_marker_failures_before_retrying() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    store
        .persist_session("old", &[Message::user("fixture")], None, None, None, None)
        .unwrap();
    mark_session_old(&store, "old", 100);
    let conn = open_db(&store);
    conn.execute_batch(
        "CREATE TRIGGER refuse_fixture_prune BEFORE DELETE ON sessions
         BEGIN SELECT RAISE(ABORT, 'fixture refused the prune'); END;",
    )
    .unwrap();

    let failed_prune = store.maybe_auto_prune_and_vacuum(90, 24, false);
    assert!(!failed_prune.skipped);
    assert_eq!(failed_prune.pruned, 0);
    assert!(failed_prune
        .error
        .unwrap()
        .contains("fixture refused the prune"));
    let count = |sql| conn.query_row(sql, [], |row| row.get::<_, u32>(0)).unwrap();
    assert_eq!(count("SELECT COUNT(*) FROM sessions WHERE id = 'old'"), 1);
    assert_eq!(
        count("SELECT COUNT(*) FROM messages WHERE session_id = 'old'"),
        1
    );
    assert_eq!(store.get_meta("last_auto_prune").unwrap(), None);

    conn.execute_batch(
        "DROP TRIGGER refuse_fixture_prune;
         CREATE TRIGGER refuse_fixture_marker BEFORE INSERT ON state_meta
         WHEN NEW.key = 'last_auto_prune'
         BEGIN SELECT RAISE(ABORT, 'fixture refused the marker'); END;",
    )
    .unwrap();
    let failed_marker = store.maybe_auto_prune_and_vacuum(90, 24, false);
    assert!(!failed_marker.skipped);
    assert_eq!(failed_marker.pruned, 1);
    assert!(failed_marker
        .error
        .unwrap()
        .contains("fixture refused the marker"));
    assert_eq!(count("SELECT COUNT(*) FROM sessions WHERE id = 'old'"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM messages WHERE session_id = 'old'"),
        0
    );
    assert_eq!(store.get_meta("last_auto_prune").unwrap(), None);

    conn.execute_batch("DROP TRIGGER refuse_fixture_marker;")
        .unwrap();
    let retry = store.maybe_auto_prune_and_vacuum(90, 24, false);
    assert!(!retry.skipped);
    assert_eq!(retry.pruned, 0);
    assert!(retry.error.is_none());
    assert!(store.maybe_auto_prune_and_vacuum(90, 24, false).skipped);
}

#[test]
fn test_auto_maintenance_respects_interval_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![Message::user("old"), Message::assistant("done")];

    sp.persist_session("old-1", &messages, None, None, None, None)
        .unwrap();
    mark_session_old(&sp, "old-1", 100);
    let first = sp.maybe_auto_prune_and_vacuum(90, 24, false);
    assert!(!first.skipped);
    assert_eq!(first.pruned, 1);

    sp.persist_session("old-2", &messages, None, None, None, None)
        .unwrap();
    mark_session_old(&sp, "old-2", 100);
    let second = sp.maybe_auto_prune_and_vacuum(90, 24, false);
    assert!(second.skipped);
    assert_eq!(second.pruned, 0);

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let still_there: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions WHERE id='old-2'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(still_there, 1);
}

#[test]
fn test_auto_maintenance_no_prunable_rows_skips_vacuum() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![Message::user("fresh"), Message::assistant("ok")];
    sp.persist_session("fresh-1", &messages, None, None, None, None)
        .unwrap();

    let result = sp.maybe_auto_prune_and_vacuum(90, 24, true);
    assert!(!result.skipped);
    assert_eq!(result.pruned, 0);
    assert!(!result.vacuumed);
    assert!(sp.get_meta("last_auto_prune").unwrap().is_some());
}

#[test]
fn test_auto_maintenance_corrupt_marker_is_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = vec![Message::user("old"), Message::assistant("done")];
    sp.persist_session("old-1", &messages, None, None, None, None)
        .unwrap();
    mark_session_old(&sp, "old-1", 100);
    sp.set_meta("last_auto_prune", "not-a-timestamp").unwrap();

    let result = sp.maybe_auto_prune_and_vacuum(90, 24, false);
    assert!(!result.skipped);
    assert_eq!(result.pruned, 1);
}

fn imported_child(messages: &[(Message, String)]) -> ImportedSession<'_> {
    ImportedSession {
        id: "child",
        model: Some("glm-5.3"),
        platform: Some("cli"),
        title: None,
        system_prompt: None,
        model_config: Some(r#"{"reasoning_effort":"high"}"#),
        parent_session_id: Some("parent"),
        created_at: "2026-10-01T09:00:00+00:00",
        updated_at: "2026-10-01T09:30:00+00:00",
        ended_at: Some("2026-10-01T09:31:00+00:00"),
        end_reason: Some("compression"),
        messages,
    }
}

#[test]
fn import_sessions_keeps_recorded_times_lineage_and_end_state() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let transcript = [
        Message::user("imported question"),
        Message::assistant("imported answer"),
    ];
    let message_times = ["2026-10-01T09:00:05+00:00", "2026-10-01T09:29:00.500+00:00"];
    let messages: Vec<(Message, String)> = transcript
        .iter()
        .cloned()
        .zip(message_times.map(String::from))
        .collect();
    sp.import_sessions(|import| import.add_session(&imported_child(&messages)))
        .unwrap();

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let row: (String, String, String, String, String, String, i64) = conn
        .query_row(
            "SELECT created_at, updated_at, parent_session_id, model_config, end_reason,
                    ended_at, message_count
             FROM sessions WHERE id = 'child'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        (
            "2026-10-01T09:00:00+00:00".to_string(),
            "2026-10-01T09:30:00+00:00".to_string(),
            "parent".to_string(),
            r#"{"reasoning_effort":"high"}"#.to_string(),
            "compression".to_string(),
            "2026-10-01T09:31:00+00:00".to_string(),
            2
        )
    );
    let stored_times: Vec<String> = conn
        .prepare("SELECT created_at FROM messages WHERE session_id = 'child' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(stored_times, message_times);
    assert_eq!(sp.load_session("child").unwrap(), transcript);
    assert_eq!(fts_match_rows(&sp, "imported").len(), 2);
}

#[test]
fn import_sessions_writes_nothing_when_the_import_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let messages = [(
        Message::user("imported question"),
        "2026-10-01T09:00:05+00:00".to_string(),
    )];
    let error = sp
        .import_sessions(|import| {
            import.add_session(&imported_child(&messages))?;
            Err::<(), _>(AgentError::Config("later record is invalid".into()))
        })
        .unwrap_err();
    assert!(error.to_string().contains("later record is invalid"));

    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM sessions) + (SELECT COUNT(*) FROM messages)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

/// The delete and update triggers this crate created before they used FTS5's 'delete' command.
const OLD_FTS_TRIGGERS: &str = "DROP TRIGGER messages_ad;
    DROP TRIGGER messages_au;
    CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
        DELETE FROM messages_fts WHERE rowid = old.id;
    END;
    CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
        DELETE FROM messages_fts WHERE rowid = old.id;
        INSERT INTO messages_fts(rowid, content, session_id, role)
        VALUES (new.id, new.content, new.session_id, new.role);
    END;";

fn open_db(sp: &SessionPersistence) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    assert!(SessionPersistence::fts_table_exists(&conn).unwrap());
    conn
}

/// FTS5's own check of the index against `messages`.
fn fts_index_check(conn: &rusqlite::Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO messages_fts(messages_fts, rank) VALUES('integrity-check', 1)",
        [],
    )
}

fn fts_hits(conn: &rusqlite::Connection, word: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH ?1",
        params![word],
        |row| row.get(0),
    )
    .unwrap()
}

fn fts_delete_triggers(conn: &rusqlite::Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "SELECT sql FROM sqlite_master
             WHERE type = 'trigger' AND name IN ('messages_ad', 'messages_au') ORDER BY name",
        )
        .unwrap();
    stmt.query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn fts_index_blocks(conn: &rusqlite::Connection) -> Vec<(i64, Vec<u8>)> {
    let mut stmt = conn
        .prepare("SELECT id, block FROM messages_fts_data ORDER BY id")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A store indexed under the old triggers, whose deleted and edited messages left it damaged.
fn store_damaged_by_old_fts_triggers(sp: &SessionPersistence) {
    sp.persist_session(
        "kept",
        &[
            Message::user("golf lemon"),
            Message::assistant("hotel lemon"),
        ],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    sp.persist_session(
        "dropped",
        &[Message::user("india lime")],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let conn = open_db(sp);
    conn.execute_batch(OLD_FTS_TRIGGERS).unwrap();
    conn.execute("DELETE FROM messages WHERE session_id = 'dropped'", [])
        .unwrap();
    conn.execute(
        "UPDATE messages SET content = 'juliet melon' WHERE content = 'golf lemon'",
        [],
    )
    .unwrap();
    let damage = fts_index_check(&conn).expect_err("the old triggers damage the index");
    assert!(
        SessionPersistence::is_fts_index_mismatch(&damage),
        "{damage}"
    );
}

#[test]
fn fts_index_matches_messages_after_rewind_restore_rewrite_prune_and_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let turns = [
        Message::user("alpha kiwi"),
        Message::assistant("bravo kiwi"),
        Message::user("charlie mango"),
        Message::assistant("delta mango"),
    ];
    sp.persist_session("kept", &turns, None, None, None, None)
        .unwrap();
    let rewound = sp
        .rewind_active_user_turns("kept", 1)
        .unwrap()
        .expect("a turn to rewind");
    sp.restore_rewound_since("kept", rewound.target_message_id)
        .unwrap();
    sp.rewind_active_user_turns("kept", 1).unwrap();
    // Rewrites the live transcript and keeps the rewound rows.
    sp.persist_session(
        "kept",
        &[
            Message::user("alpha kiwi"),
            Message::assistant("echo papaya"),
        ],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    sp.persist_session(
        "deleted",
        &[Message::user("foxtrot quince")],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    assert!(sp.delete_session("deleted").unwrap());
    sp.persist_session(
        "pruned",
        &[Message::user("golf raisin")],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    mark_session_old(&sp, "pruned", 40);
    assert_eq!(sp.prune_sessions(30).unwrap(), 1);

    let conn = open_db(&sp);
    fts_index_check(&conn).expect("the index matches messages");
    assert_eq!(fts_hits(&conn, "quince"), 0);
    assert_eq!(fts_hits(&conn, "raisin"), 0);
    assert_eq!(fts_hits(&conn, "papaya"), 1);
    assert_eq!(fts_hits(&conn, "mango"), 2, "rewound rows stay indexed");
}

#[test]
fn opening_a_store_replaces_the_old_fts_triggers_and_rebuilds_the_index_they_damaged() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    store_damaged_by_old_fts_triggers(&sp);

    sp.ensure_db().unwrap();

    let conn = open_db(&sp);
    fts_index_check(&conn).expect("the index is rebuilt");
    assert!(fts_delete_triggers(&conn)
        .iter()
        .all(|sql| sql.contains("'delete'")));
    assert_eq!(fts_hits(&conn, "lime"), 0);
    assert_eq!(fts_hits(&conn, "golf"), 0);
    assert_eq!(fts_hits(&conn, "melon"), 1);
    assert_eq!(fts_hits(&conn, "lemon"), 1);
    // The new triggers keep it sound.
    conn.execute("DELETE FROM messages WHERE content = 'juliet melon'", [])
        .unwrap();
    fts_index_check(&conn).expect("the index matches messages after a delete");
}

#[test]
fn a_sound_fts_index_keeps_its_data_when_its_old_triggers_are_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    // Separate writes give the index several segments, which a rebuild would merge.
    for (id, text) in [("one", "kilo"), ("two", "lima"), ("three", "mike")] {
        sp.persist_session(id, &[Message::user(text)], None, None, None, None)
            .unwrap();
    }
    let conn = open_db(&sp);
    conn.execute_batch(OLD_FTS_TRIGGERS).unwrap();
    fts_index_check(&conn).expect("inserts alone keep the index sound");
    let blocks = fts_index_blocks(&conn);

    sp.ensure_db().unwrap();

    assert_eq!(fts_index_blocks(&conn), blocks, "the index was rewritten");
    let triggers = fts_delete_triggers(&conn);
    assert!(triggers.iter().all(|sql| sql.contains("'delete'")));
    // A current store is left as it is.
    sp.ensure_db().unwrap();
    assert_eq!(fts_index_blocks(&conn), blocks);
    assert_eq!(fts_delete_triggers(&conn), triggers);
}

#[test]
fn the_fts_trigger_repair_commits_once_and_a_refused_commit_changes_nothing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Commits made by one `ensure_fts_schema`; a hook returning true turns each into a rollback.
    fn repair_commits(sp: &SessionPersistence, refuse: bool) -> usize {
        let commits = Arc::new(AtomicUsize::new(0));
        let mut conn = open_db(sp);
        let seen = Arc::clone(&commits);
        conn.commit_hook(Some(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            refuse
        }))
        .unwrap();
        SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap();
        commits.load(Ordering::SeqCst)
    }

    let refused_dir = tempfile::tempdir().unwrap();
    let refused = SessionPersistence::new(refused_dir.path());
    store_damaged_by_old_fts_triggers(&refused);
    let old_triggers = fts_delete_triggers(&open_db(&refused));
    assert_eq!(repair_commits(&refused, true), 1, "one transaction");
    // A failed repair is not retried in this process, so later opens skip the full check.
    assert_eq!(repair_commits(&refused, false), 0);
    let conn = open_db(&refused);
    assert!(fts_index_check(&conn).is_err(), "the index was changed");
    assert_eq!(fts_delete_triggers(&conn), old_triggers);

    let repaired_dir = tempfile::tempdir().unwrap();
    let repaired = SessionPersistence::new(repaired_dir.path());
    store_damaged_by_old_fts_triggers(&repaired);
    assert_eq!(repair_commits(&repaired, false), 1, "one transaction");
    fts_index_check(&open_db(&repaired)).expect("the index is rebuilt");
}

#[test]
fn only_an_index_that_no_longer_matches_its_messages_is_rebuilt() {
    let failure = |extended_code| {
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(extended_code), None)
    };
    assert!(SessionPersistence::is_fts_index_mismatch(&failure(
        rusqlite::ffi::SQLITE_CORRUPT_VTAB
    )));
    // Damage to the database file itself, which a rebuild would write into.
    assert!(!SessionPersistence::is_fts_index_mismatch(&failure(
        rusqlite::ffi::SQLITE_CORRUPT
    )));
    assert!(!SessionPersistence::is_fts_index_mismatch(&failure(
        rusqlite::ffi::SQLITE_BUSY
    )));
}

#[test]
fn a_repair_blocked_by_another_writer_runs_once_the_lock_is_released() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    store_damaged_by_old_fts_triggers(&sp);
    let old_triggers = fts_delete_triggers(&open_db(&sp));
    let writer = open_db(&sp);
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();

    let conn = open_db(&sp);
    SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap();
    assert_eq!(
        fts_delete_triggers(&conn),
        old_triggers,
        "repaired under a lock"
    );

    writer.execute_batch("COMMIT").unwrap();
    SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap();
    fts_index_check(&conn).expect("the index is rebuilt once the lock is free");
    assert!(fts_delete_triggers(&conn)
        .iter()
        .all(|sql| sql.contains("'delete'")));
}

#[test]
fn a_repair_whose_commit_waits_on_a_reader_runs_once_the_reader_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    store_damaged_by_old_fts_triggers(&sp);
    let old_triggers = fts_delete_triggers(&open_db(&sp));
    // A read transaction's SHARED lock, which the repair's COMMIT has to wait out.
    let reader = open_db(&sp);
    reader.execute_batch("BEGIN").unwrap();
    reader
        .query_row("SELECT COUNT(*) FROM messages", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();

    let conn = open_db(&sp);
    conn.busy_timeout(std::time::Duration::from_millis(50))
        .unwrap();
    SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap();
    assert_eq!(
        fts_delete_triggers(&conn),
        old_triggers,
        "committed under a reader"
    );

    reader.execute_batch("COMMIT").unwrap();
    SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap();
    fts_index_check(&conn).expect("the index is rebuilt once the reader has finished");
    assert!(fts_delete_triggers(&conn)
        .iter()
        .all(|sql| sql.contains("'delete'")));
}

#[test]
fn a_failed_repair_of_a_store_missing_a_trigger_changes_none_of_its_triggers() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    store_damaged_by_old_fts_triggers(&sp);
    let conn = open_db(&sp);
    conn.execute_batch("DROP TRIGGER messages_au").unwrap();
    let before = fts_delete_triggers(&conn);
    assert_eq!(before.len(), 1);

    // Refusing writes to the index makes the repair's integrity check fail.
    let mut failing = open_db(&sp);
    failing
        .authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Insert {
                table_name: "messages_fts",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let failed = SessionPersistence::ensure_fts_schema(&failing, &sp.db_path);
    drop(failing);

    assert_eq!(fts_delete_triggers(&conn), before, "a trigger changed");
    // A store missing a trigger is not usable as it is, so the failure is reported.
    assert!(failed.is_err());
    // Without both triggers the store is not left alone: the next open repairs it.
    SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap();
    fts_index_check(&conn).expect("the index is rebuilt");
    assert_eq!(fts_delete_triggers(&conn).len(), 2);
}

#[test]
fn fts_schema_reports_an_unreadable_trigger_inventory() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.ensure_db().unwrap();
    let mut conn = open_db(&sp);
    let triggers = fts_delete_triggers(&conn);
    conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Function {
            function_name: "count",
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }))
    .unwrap();

    let error = SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap_err();
    assert!(matches!(
        error,
        AgentError::Io(message) if message.starts_with("Failed to inspect the sessions FTS triggers")
    ));
    conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    assert_eq!(fts_delete_triggers(&conn), triggers);
    assert!(SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap());
}

#[test]
fn fts_schema_can_retry_after_index_creation_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE messages (id INTEGER PRIMARY KEY, content TEXT, session_id TEXT, role TEXT);
         INSERT INTO messages (content, session_id, role) VALUES ('cedar', 'archive', 'user');",
    )
    .unwrap();
    SessionPersistence::rebuild_primary_fts_index(&conn).unwrap();
    assert!(!SessionPersistence::fts_table_exists(&conn).unwrap());
    conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::CreateVtable {
            table_name: "messages_fts",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }))
    .unwrap();

    let error = SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap_err();
    assert!(matches!(
        error,
        AgentError::Io(message) if message.starts_with("Failed to create FTS schema for sessions db")
    ));
    assert!(!SessionPersistence::fts_table_exists(&conn).unwrap());
    conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    assert!(SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap());
    assert_eq!(fts_hits(&conn, "cedar"), 1);
}

/// Messages saved whilst the insert trigger was missing are indexed once an open restores it.
#[test]
fn messages_saved_without_the_insert_trigger_are_indexed_when_it_returns() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session(
        "before",
        &[Message::user("india kiwi")],
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let mut conn = open_db(&sp);
    conn.execute_batch("DROP TRIGGER messages_ai").unwrap();
    // Written directly: each store call opens through the schema check, which restores it.
    conn.execute(
        "INSERT INTO messages (session_id, role, content, created_at)
         VALUES ('before', 'user', 'juliet mango', '2026-11-26T00:00:00Z')",
        [],
    )
    .unwrap();
    assert_eq!(fts_hits(&conn, "mango"), 0, "indexed without the trigger");

    let mut writer = open_db(&sp);
    let write_transaction = writer
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let error = SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap_err();
    assert!(matches!(
        error,
        AgentError::Io(message) if message.starts_with("Failed to restore the sessions FTS insert trigger")
    ));
    assert_eq!(fts_hits(&conn, "mango"), 0);
    write_transaction.commit().unwrap();

    let (restored, logged) =
        capture_storage_logs(|| SessionPersistence::ensure_fts_schema(&conn, &sp.db_path));
    assert!(restored.unwrap());
    assert!(logged.contains("rebuilt the sessions FTS index after restoring its insert trigger"));
    assert_eq!(
        fts_hits(&conn, "mango"),
        1,
        "the missed message is not indexed"
    );
    assert_eq!(fts_hits(&conn, "kiwi"), 1);

    // A later denied rebuild must leave the restored index readable.
    conn.execute_batch("DROP TRIGGER messages_ai").unwrap();
    conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Insert {
            table_name: "messages_fts",
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }))
    .unwrap();
    let error = SessionPersistence::ensure_fts_schema(&conn, &sp.db_path).unwrap_err();
    assert!(matches!(
        error,
        AgentError::Io(message) if message.starts_with("Failed to restore the sessions FTS insert trigger")
    ));
    conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    let trigger_present = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = 'messages_ai')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap();
    assert!(!trigger_present);
    assert_eq!(fts_hits(&conn, "mango"), 1);
    fts_index_check(&conn).expect("the index matches messages");
}

#[test]
fn host_capture_and_rewind_share_the_transcript_transaction() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(tmp.path());
    let before = vec![Message::user("original")];
    store
        .persist_session_after_compression("logical", &[], &before, None, None, None)
        .unwrap();
    let mut after = before.clone();
    after.push(Message::user("new turn"));

    let capture = |tx: &rusqlite::Transaction<'_>, id: &str| {
        assert_eq!(id, "logical");
        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND active = 1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        tx.execute_batch("CREATE TABLE fixture_capture (id TEXT NOT NULL);")
            .unwrap();
        tx.execute("INSERT INTO fixture_capture VALUES (?1)", [id])
            .unwrap();
    };

    assert!(store
        .persist_session_with_capture("logical", &[], &after, None, None, None, |tx, id| {
            capture(tx, id);
            Err(AgentError::Io("refuse capture".into()))
        })
        .is_err());
    assert_eq!(store.load_session("logical").unwrap(), before);

    store
        .persist_session_with_capture("logical", &[], &after, None, None, None, |tx, id| {
            capture(tx, id);
            Ok(())
        })
        .unwrap();
    assert_eq!(store.load_session("logical").unwrap(), after);

    assert!(store
        .rewind_active_user_turns_with("logical", 1, |tx, id, target| {
            assert_eq!(id, "logical");
            let body: String = tx
                .query_row(
                    "SELECT content FROM messages WHERE id = ?1 AND active = 1",
                    [target],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(body, "new turn");
            tx.execute("DELETE FROM fixture_capture WHERE id = ?1", [id])
                .unwrap();
            Err(AgentError::Io("refuse rewind".into()))
        })
        .is_err());
    assert_eq!(store.load_session("logical").unwrap(), after);

    let outcome = store
        .rewind_active_user_turns_with("logical", 1, |tx, id, _| {
            assert_eq!(
                tx.execute("DELETE FROM fixture_capture WHERE id = ?1", [id])
                    .unwrap(),
                1
            );
            Ok(())
        })
        .unwrap()
        .unwrap();
    assert_eq!(outcome.target_content.as_deref(), Some("new turn"));
    assert_eq!(
        SessionPersistence::new(tmp.path())
            .load_session("logical")
            .unwrap(),
        before
    );
}

#[test]
fn rewind_active_user_turns_checked_with_enforces_count_and_target_content() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(tmp.path());
    let before = vec![Message::user("first"), Message::assistant("a1")];
    let after = vec![
        Message::user("first"),
        Message::assistant("a1"),
        Message::user("second"),
        Message::assistant("a2"),
    ];
    store
        .persist_session_with_capture("checked", &[], &after, None, None, None, |_, _| Ok(()))
        .unwrap();

    // Mismatched turn count returns Ok(None) without invoking the hook.
    assert!(store
        .rewind_active_user_turns_checked_with(
            "checked",
            Some(1),
            Some(Some("second")),
            1,
            |_, _, _| { panic!("count mismatch must not invoke hook") }
        )
        .unwrap()
        .is_none());
    // Mismatched target content returns Ok(None) without invoking the hook.
    assert!(store
        .rewind_active_user_turns_checked_with(
            "checked",
            Some(2),
            Some(Some("other")),
            1,
            |_, _, _| { panic!("content mismatch must not invoke hook") }
        )
        .unwrap()
        .is_none());
    // Expected NULL target content against non-NULL durable content returns Ok(None) without invoking the hook.
    assert!(store
        .rewind_active_user_turns_checked_with("checked", Some(2), Some(None), 1, |_, _, _| {
            panic!("null content mismatch must not invoke hook")
        })
        .unwrap()
        .is_none());
    assert_eq!(store.load_session("checked").unwrap(), after);

    // Exact count + target content applies the rewind and runs the hook.
    let mut called = false;
    let outcome = store
        .rewind_active_user_turns_checked_with(
            "checked",
            Some(2),
            Some(Some("second")),
            1,
            |_, id, _| {
                assert_eq!(id, "checked");
                called = true;
                Ok(())
            },
        )
        .unwrap()
        .unwrap();
    assert!(called);
    assert_eq!(outcome.target_content.as_deref(), Some("second"));
    assert_eq!(store.load_session("checked").unwrap(), before);
}

#[test]
fn test_vacuum_warns_when_fts_table_missing_and_rewind_fails_when_messages_table_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.persist_session("s1", &[Message::user("hello")], None, None, None, None)
        .unwrap();

    let conn = rusqlite::Connection::open(tmp.path().join("sessions.db")).unwrap();
    conn.execute_batch("DROP TABLE messages_fts;").unwrap();
    drop(conn);

    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::io::sink)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        sp.vacuum().unwrap();
    });
}
