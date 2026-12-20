use std::sync::Arc;

use serde_json::Map;

use super::super::{Chat, Conn, Origin, Request};
use super::list;

#[tokio::test]
async fn a_panicked_reader_reports_the_method_without_disclosing_its_payload() {
    for method in ["session.list", "session.most_recent"] {
        let error = super::read_sessions(method, || panic!("internal database detail"))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            (super::READ_FAILED, format!("{method} stopped unexpectedly"))
        );
    }
}

#[test]
fn restricted_listing_reaches_a_session_after_a_whole_page_of_hidden_rows() {
    let home = tempfile::tempdir().unwrap();
    super::SessionPersistence::new(home.path())
        .persist_session("visible", &[], None, None, None, None)
        .unwrap();
    let mut db = rusqlite::Connection::open(home.path().join("sessions.db")).unwrap();
    let tx = db.transaction().unwrap();
    tx.execute(
        "UPDATE sessions SET created_at = ?1, updated_at = ?1",
        ["2025-01-01T00:00:00Z"],
    )
    .unwrap();
    for n in 0..super::MAX_LIMIT {
        tx.execute(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES (?1, ?2, ?2)",
            rusqlite::params![format!("hidden-{n}"), "2026-01-01T00:00:00Z"],
        )
        .unwrap();
    }
    tx.execute(
        "INSERT INTO sessions (id, created_at, updated_at) VALUES ('newest', ?1, ?1)",
        ["2027-01-01T00:00:00Z"],
    )
    .unwrap();
    tx.commit().unwrap();
    let allowed = ["visible".to_owned(), "newest".to_owned()].into();
    let first = super::page(home.path(), 1, 0, Some(&allowed)).unwrap();
    assert_eq!(first["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(first["sessions"][0]["id"], "newest");
    assert_eq!(first["next_offset"], 1);
    let page = super::page(home.path(), 1, 1, Some(&allowed)).unwrap();
    assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(page["sessions"][0]["id"], "visible");
    assert!(page["next_offset"].is_null());
}

#[test]
fn restricted_listing_keeps_database_errors_private() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("sessions.db"), b"private invalid data").unwrap();
    let allowed = ["visible".to_owned()].into();
    assert_eq!(
        super::page(home.path(), 1, 0, Some(&allowed)).unwrap_err(),
        (5000, "the sessions database cannot be read".into())
    );
}

/// The default credential can list from any accepted origin.
#[test]
fn every_origin_may_list() {
    let home = tempfile::tempdir().unwrap();
    hermes_agent::SessionPersistence::new(home.path())
        .persist_session("one", &[], None, Some("cli"), None, None)
        .unwrap();
    let config = hermes_config::load_config(home.path().to_str()).unwrap();
    let chat = Arc::new(Chat::new(config));
    let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for origin in [Origin::Local, Origin::Webapp, Origin::Remote] {
        let mut conn = Conn::new(1, outbox.clone(), false);
        conn.origin = origin;
        let request = Request {
            chat: Arc::clone(&chat),
            conn,
            params: Map::new(),
        };
        let page = runtime.block_on(list(request)).unwrap();
        assert_eq!(page["sessions"][0]["id"], "one", "{origin:?}");
    }
}
