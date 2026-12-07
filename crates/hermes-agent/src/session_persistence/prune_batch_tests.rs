//! Batched pruning: each write transaction holds the lock briefly, keeps compression lineages
//! whole and rechecks what it keeps.

use super::*;
use std::time::Duration;

const RETENTION_DAYS: u32 = 30;

fn store() -> (tempfile::TempDir, SessionPersistence, rusqlite::Connection) {
    let tmp = tempfile::tempdir().unwrap();
    let sp = SessionPersistence::new(tmp.path());
    sp.ensure_db().unwrap();
    let conn = rusqlite::Connection::open(&sp.db_path).unwrap();
    (tmp, sp, conn)
}

/// Inserts a session last updated `days_old` days ago.
fn insert_session(
    conn: &rusqlite::Connection,
    id: &str,
    parent: Option<&str>,
    end_reason: Option<&str>,
    days_old: i64,
) {
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(24 * days_old));
    conn.execute(
        "INSERT INTO sessions (id, created_at, updated_at, parent_session_id, end_reason)
         VALUES (?1, ?2, ?2, ?3, ?4)",
        params![id, ts, parent, end_reason],
    )
    .unwrap();
}

fn insert_stale_sessions(conn: &rusqlite::Connection, count: usize) {
    for i in 0..count {
        insert_session(conn, &format!("old-{i:03}"), None, Some("completed"), 40);
    }
}

fn session_ids(conn: &rusqlite::Connection) -> Vec<String> {
    conn.prepare("SELECT id FROM sessions ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn parent_of(conn: &rusqlite::Connection, id: &str) -> Option<String> {
    conn.query_row(
        "SELECT parent_session_id FROM sessions WHERE id = ?1",
        params![id],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn another_writer_commits_between_prune_batches() {
    let (_tmp, sp, conn) = store();
    insert_stale_sessions(&conn, 120);

    let mut started = Vec::new();
    let pruned = sp
        .prune_sessions_in_batches(RETENTION_DAYS, 50, |index, _| {
            started.push(index);
            if index > 0 {
                // A short wait proves the prune holds no lock between batches.
                let writer = rusqlite::Connection::open(&sp.db_path).unwrap();
                writer.busy_timeout(Duration::from_millis(50)).unwrap();
                insert_session(&writer, &format!("live-{index}"), None, None, 0);
            }
        })
        .unwrap();

    assert_eq!(pruned, 120);
    assert_eq!(started, [0, 1, 2]);
    assert_eq!(session_ids(&conn), ["live-1", "live-2"]);
}

#[test]
fn a_compression_lineage_larger_than_a_batch_stays_in_one_batch() {
    let (_tmp, _sp, conn) = store();
    insert_session(&conn, "anc", None, Some("compression"), 40);
    insert_session(&conn, "mid", Some("anc"), Some("compression"), 40);
    insert_session(&conn, "leaf", Some("mid"), Some("completed"), 40);
    for id in ["s0", "s1", "s2"] {
        insert_session(&conn, id, None, Some("completed"), 40);
    }
    let ids: Vec<String> = ["s0", "s1", "anc", "s2", "mid", "leaf"]
        .map(String::from)
        .to_vec();

    let batches = SessionPersistence::lineage_batches(&conn, ids.clone(), 2).unwrap();

    let lineage = ["anc", "mid", "leaf"];
    let holding: Vec<&Vec<String>> = batches
        .iter()
        .filter(|batch| batch.iter().any(|id| lineage.contains(&id.as_str())))
        .collect();
    assert_eq!(holding.len(), 1, "{batches:?}");
    assert!(lineage
        .iter()
        .all(|id| holding[0].contains(&id.to_string())));
    let mut all = batches.concat();
    all.sort();
    let mut expected = ids;
    expected.sort();
    assert_eq!(all, expected);
}

#[test]
fn only_compression_edges_join_a_batch() {
    let (_tmp, _sp, conn) = store();
    insert_session(&conn, "branch-parent", None, Some("completed"), 40);
    insert_session(&conn, "branch", Some("branch-parent"), None, 40);
    insert_session(&conn, "compressed", None, Some("compression"), 40);
    insert_session(&conn, "continuation", Some("compressed"), None, 40);
    let batches = |ids: [&str; 2]| {
        SessionPersistence::lineage_batches(&conn, ids.map(String::from).to_vec(), 1).unwrap()
    };

    assert_eq!(batches(["branch-parent", "branch"]).len(), 2);
    assert_eq!(batches(["compressed", "continuation"]).len(), 1);
}

#[test]
fn a_lineage_across_the_batch_size_is_deleted_or_kept_whole() {
    let (_tmp, sp, conn) = store();
    insert_session(&conn, "a1", None, Some("compression"), 40);
    insert_session(&conn, "a2", Some("a1"), Some("compression"), 40);
    insert_session(&conn, "a3", Some("a2"), Some("completed"), 40);
    insert_session(&conn, "b1", None, Some("compression"), 40);
    insert_session(&conn, "b2", Some("b1"), Some("compression"), 40);
    insert_session(&conn, "b3", Some("b2"), None, 0);

    assert_eq!(
        sp.prune_sessions_in_batches(RETENTION_DAYS, 2, |_, _| {})
            .unwrap(),
        3
    );
    assert_eq!(session_ids(&conn), ["b1", "b2", "b3"]);
    assert_eq!(parent_of(&conn, "b3").as_deref(), Some("b2"));
}

#[test]
fn a_held_write_lock_stops_the_prune_after_committed_batches() {
    let (tmp, sp, conn) = store();
    insert_stale_sessions(&conn, 120);
    let archives = archive_a_result_for(tmp.path(), &["old-000", "old-119"]);

    let mut blocker = None;
    let pruned = sp
        .prune_sessions_in_batches(RETENTION_DAYS, 50, |index, prune_conn| {
            if index == 1 {
                prune_conn.busy_timeout(Duration::from_millis(10)).unwrap();
                let writer = rusqlite::Connection::open(&sp.db_path).unwrap();
                writer.execute_batch("BEGIN IMMEDIATE").unwrap();
                blocker = Some(writer);
            }
        })
        .unwrap();
    drop(blocker);

    assert_eq!(pruned, 50);
    let left = session_ids(&conn);
    assert_eq!(left.len(), 70);
    assert_eq!(left[0], "old-050");
    // The committed batch's archives go even though the prune stopped.
    let names = archive_names(&archives);
    assert_eq!(names.len(), 1);
    assert!(names[0].starts_with("old-119."), "{names:?}");
}

#[test]
fn a_held_write_lock_before_any_batch_fails_the_prune() {
    let (_tmp, sp, conn) = store();
    insert_stale_sessions(&conn, 3);

    let mut blocker = None;
    let error = sp
        .prune_sessions_in_batches(RETENTION_DAYS, 50, |_, prune_conn| {
            prune_conn.busy_timeout(Duration::from_millis(10)).unwrap();
            let writer = rusqlite::Connection::open(&sp.db_path).unwrap();
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            blocker = Some(writer);
        })
        .unwrap_err();
    drop(blocker);

    assert!(
        error.to_string().contains("Failed to prune sessions"),
        "{error}"
    );
    assert_eq!(session_ids(&conn).len(), 3);
}

#[test]
fn a_continuation_written_after_selection_keeps_its_lineage() {
    let (_tmp, sp, conn) = store();
    insert_session(&conn, "anc", None, Some("compression"), 40);
    insert_session(&conn, "mid", Some("anc"), Some("compression"), 40);
    insert_session(&conn, "other", None, Some("completed"), 40);

    let pruned = sp
        .prune_sessions_in_batches(RETENTION_DAYS, 50, |_, _| {
            insert_session(&conn, "late", Some("mid"), None, 0);
        })
        .unwrap();

    assert_eq!(pruned, 1);
    assert_eq!(session_ids(&conn), ["anc", "late", "mid"]);
    assert_eq!(parent_of(&conn, "late").as_deref(), Some("mid"));
    assert_eq!(parent_of(&conn, "mid").as_deref(), Some("anc"));
}

#[test]
fn an_error_other_than_a_lock_after_committed_batches_fails_the_prune() {
    let (_tmp, sp, conn) = store();
    insert_stale_sessions(&conn, 120);

    let error = sp
        .prune_sessions_in_batches(RETENTION_DAYS, 50, |index, prune_conn| {
            if index == 1 {
                prune_conn.execute_batch("PRAGMA query_only = ON").unwrap();
            }
        })
        .unwrap_err();

    assert!(
        error.to_string().contains("Failed to prune sessions"),
        "{error}"
    );
    // The batch committed before the error stays deleted.
    assert_eq!(session_ids(&conn).len(), 70);
}
