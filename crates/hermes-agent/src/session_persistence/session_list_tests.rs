use super::SessionPersistence;

fn insert(store: &SessionPersistence, id: &str, platform: Option<&str>, created: &str, count: i64) {
    rusqlite::Connection::open(store.db_path())
        .unwrap()
        .execute(
            "INSERT INTO sessions (id, platform, created_at, updated_at, message_count)
             VALUES (?1, ?2, ?3, ?3, ?4)",
            rusqlite::params![id, platform, created, count],
        )
        .unwrap();
}

fn ids(page: &super::SessionPage) -> Vec<&str> {
    page.sessions.iter().map(|s| s.id.as_str()).collect()
}

#[test]
fn a_page_is_newest_first_without_tool_runs_and_names_where_the_next_starts() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    store
        .persist_session("seed", &[], None, None, None, None)
        .unwrap();
    insert(&store, "a", Some("cli"), "2030-12-01T10:00:01+00:00", 4);
    insert(&store, "b", None, "2030-12-01T10:00:02+00:00", -3);
    insert(&store, "c", Some("tool"), "2030-12-01T10:00:03+00:00", 1);
    insert(&store, "d", Some("cli"), "2030-12-01T10:00:02+00:00", 1);

    let first = store.list_session_page(2, 0).unwrap();
    assert_eq!(ids(&first), ["d", "b"]);
    assert_eq!(first.next_offset, Some(2));
    // A count that is not a count reads as none.
    assert_eq!(first.sessions[1].message_count, 0);
    assert_eq!(first.sessions[1].platform, None);
    let rest = store.list_session_page(2, 2).unwrap();
    assert_eq!(ids(&rest), ["a", "seed"]);
    assert_eq!(rest.next_offset, None);
    assert_eq!(rest.sessions[0].message_count, 4);
    assert_eq!(rest.sessions[0].platform.as_deref(), Some("cli"));
    // A limit that no count can follow still answers.
    let all = store.list_session_page(usize::MAX, usize::MAX).unwrap();
    assert!(all.sessions.is_empty() && all.next_offset.is_none());
}

/// Each compression stores the replaced turns as a row ended by compression that copies the
/// session's platform, title and start; the conversation is still one entry, the live one.
#[test]
fn a_compressed_session_is_listed_once_as_its_live_conversation() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    let old = vec![hermes_core::Message::user("OLD-TURN")];
    store
        .persist_session_after_compression(
            "live",
            &[old.clone(), old],
            &[hermes_core::Message::user("NEW-TURN")],
            None,
            Some("desktop"),
            None,
        )
        .unwrap();
    let page = store.list_session_page(5, 0).unwrap();
    assert_eq!(ids(&page), ["live"]);
    assert_eq!(page.sessions[0].preview, "NEW-TURN");
    assert_eq!(page.next_offset, None);
}

/// Paging is by offset, as documented: a session started between 2 page reads repeats the last
/// entry of the first page, and one deleted between them skips an entry.
#[test]
fn offsets_drift_when_sessions_are_added_or_deleted_between_pages() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    store
        .persist_session("seed", &[], None, None, None, None)
        .unwrap();
    rusqlite::Connection::open(store.db_path())
        .unwrap()
        .execute("DELETE FROM sessions", [])
        .unwrap();
    for (id, second) in [("a", 1), ("b", 2), ("c", 3), ("d", 4)] {
        insert(
            &store,
            id,
            Some("cli"),
            &format!("2030-12-01T10:00:0{second}+00:00"),
            1,
        );
    }
    assert_eq!(ids(&store.list_session_page(2, 0).unwrap()), ["d", "c"]);
    insert(&store, "e", Some("cli"), "2030-12-01T10:00:05+00:00", 1);
    assert_eq!(ids(&store.list_session_page(2, 2).unwrap()), ["c", "b"]);

    assert_eq!(ids(&store.list_session_page(2, 0).unwrap()), ["e", "d"]);
    rusqlite::Connection::open(store.db_path())
        .unwrap()
        .execute("DELETE FROM sessions WHERE id = 'e'", [])
        .unwrap();
    assert_eq!(ids(&store.list_session_page(2, 2).unwrap()), ["b", "a"]);
}

#[test]
fn no_database_is_an_empty_page_and_makes_none_and_no_table_is_an_empty_page() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    let empty = store.list_session_page(5, 0).unwrap();
    assert!(empty.sessions.is_empty() && empty.next_offset.is_none());
    assert!(!store.db_path().exists());

    rusqlite::Connection::open(store.db_path())
        .unwrap()
        .execute_batch("CREATE TABLE other (id TEXT)")
        .unwrap();
    let empty = store.list_session_page(5, 0).unwrap();
    assert!(empty.sessions.is_empty() && empty.next_offset.is_none());
}

#[test]
fn a_file_that_is_not_a_database_is_an_error() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    std::fs::write(
        store.db_path(),
        "this is not a database file at all, just text",
    )
    .unwrap();
    let error = store.list_session_page(5, 0).unwrap_err().to_string();
    assert!(error.contains("not a database"), "{error}");
}

#[test]
fn a_directory_in_the_databases_place_is_an_error() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    std::fs::create_dir(store.db_path()).unwrap();
    let error = store.list_session_page(5, 0).unwrap_err().to_string();
    assert!(error.contains("Failed to"), "{error}");
}

fn user_message(store: &SessionPersistence, session: &str, content: &str) {
    rusqlite::Connection::open(store.db_path())
        .unwrap()
        .execute(
            "INSERT INTO messages (session_id, role, content, created_at)
             VALUES (?1, 'user', ?2, '2030-12-01T10:00:00+00:00')",
            rusqlite::params![session, content],
        )
        .unwrap();
}

#[test]
fn a_store_that_fails_whilst_being_read_is_an_error_not_an_empty_page() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    store
        .persist_session("seed", &[], None, None, None, None)
        .unwrap();
    let db = rusqlite::Connection::open(store.db_path()).unwrap();
    for n in 0..400 {
        db.execute(
            "INSERT INTO sessions (id, platform, created_at, updated_at, system_prompt)
             VALUES (?1, 'cli', ?2, ?2, ?3)",
            rusqlite::params![
                format!("s{n:03}"),
                format!("2030-12-01T10:{:02}:{:02}+00:00", n / 60, n % 60),
                "p".repeat(2000)
            ],
        )
        .unwrap();
    }
    drop(db);
    // The schema page stays whole, so the query prepares and the read fails at its first step.
    let mut bytes = std::fs::read(store.db_path()).unwrap();
    let from = (bytes.len() / 4096 / 2).max(8) * 4096;
    bytes[from..].fill(0xAA);
    std::fs::write(store.db_path(), bytes).unwrap();
    store.ensure_db().unwrap();
    let error = store.list_session_page(200, 0).unwrap_err().to_string();
    assert!(error.contains("Failed to list sessions"), "{error}");
}

#[test]
fn a_store_an_older_build_made_is_listed_and_not_refused() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    rusqlite::Connection::open(store.db_path())
        .unwrap()
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, platform TEXT DEFAULT 'cli',
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL, title TEXT,
                 message_count INTEGER DEFAULT 0);
             CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL, role TEXT NOT NULL, content TEXT,
                 created_at TEXT NOT NULL);
             INSERT INTO sessions (id, created_at, updated_at)
                 VALUES ('old', '2030-12-01T10:00:00+00:00', '2030-12-01T10:00:00+00:00');",
        )
        .unwrap();
    user_message(&store, "old", "from an older build");
    let page = store.list_session_page(5, 0).unwrap();
    assert_eq!(ids(&page), ["old"]);
    assert_eq!(page.sessions[0].preview, "from an older build");
}

#[test]
fn only_the_preview_is_lost_when_the_first_message_cannot_be_read_or_starts_with_blanks() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(home.path());
    store
        .persist_session("seed", &[], None, None, None, None)
        .unwrap();
    insert(&store, "bytes", Some("cli"), "2030-12-01T10:00:02+00:00", 1);
    insert(
        &store,
        "blanks",
        Some("cli"),
        "2030-12-01T10:00:01+00:00",
        1,
    );
    rusqlite::Connection::open(store.db_path())
        .unwrap()
        .execute(
            "INSERT INTO messages (session_id, role, content, created_at)
             VALUES ('bytes', 'user', x'ff00', '2030-12-01T10:00:00+00:00')",
            [],
        )
        .unwrap();
    user_message(&store, "blanks", &format!("{}hello", " \n\t".repeat(100)));
    let page = store.list_session_page(5, 0).unwrap();
    assert_eq!(ids(&page), ["bytes", "blanks", "seed"]);
    assert_eq!(page.sessions[0].preview, "");
    assert_eq!(page.sessions[1].preview, "hello");
}
