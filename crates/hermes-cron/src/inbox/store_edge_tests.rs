use std::sync::{Arc, Barrier};

use super::store_tests::{req, tg_owner};
use super::*;

#[test]
fn pending_rows_are_never_pruned_at_owner_capacity_and_still_commit() {
    let limits = InboxLimits {
        max_rows_per_owner: 1,
        max_rows_per_profile: 5,
        ..InboxLimits::default()
    };
    let mut store = CronInboxStore::open_in_memory(limits).unwrap();
    let alice = InboxOwnerScope::from_validated_owner("p1", &tg_owner("c1", "alice")).unwrap();

    let a = store
        .begin_pending_publication(&alice, &req("job-a", "run-a", "pending-a"))
        .unwrap();
    assert!(matches!(
        store.record_delivery(&alice, &req("job-b", "run-b", "published-b")),
        Err(InboxError::ProfileQuotaExceeded)
    ));
    let bob = InboxOwnerScope::from_validated_owner("p1", &tg_owner("c2", "bob")).unwrap();
    let other_prof = InboxOwnerScope::from_validated_owner("p2", &tg_owner("c1", "alice")).unwrap();
    assert!(!store.commit_published_by_id(&bob, &a.id).unwrap());
    assert!(!store.commit_published_by_id(&other_prof, &a.id).unwrap());
    let still_pending = store.pending_publications_for_owner(&alice).unwrap();
    assert_eq!(still_pending.len(), 1);
    assert_eq!(still_pending[0].status, PublicationStatus::Pending);
    assert!(store.commit_published_by_id(&alice, &a.id).unwrap());
    assert_eq!(store.list_for_owner(&alice, 10).unwrap()[0].id, a.id);

    let b = store
        .record_delivery(&alice, &req("job-b", "run-b", "published-b"))
        .unwrap();
    let items = store.list_for_owner(&alice, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, b.id);
}

#[test]
fn pending_rows_stay_hidden_from_ordinary_reads_and_receipts_until_published() {
    let mut store = CronInboxStore::open_in_memory(InboxLimits::default()).unwrap();
    let alice = InboxOwnerScope::from_validated_owner("p1", &tg_owner("c1", "alice")).unwrap();

    let published = store
        .record_delivery(&alice, &req("job-1", "run-1", "ready"))
        .unwrap();
    let pending = store
        .begin_pending_publication(&alice, &req("job-2", "run-2", "in-flight"))
        .unwrap();

    let visible = store.list_for_owner(&alice, 10).unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, published.id);
    assert!(store
        .list_page_for_owner(&alice, Some(&pending.id), 10)
        .unwrap()
        .items
        .is_empty());
    assert_eq!(store.unread_count_for_owner(&alice).unwrap(), 1);
    assert!(!store.mark_read_for_owner(&alice, &pending.id).unwrap());
    assert!(!store
        .mark_run_read_for_owner(&alice, "job-2", "run-2")
        .unwrap());

    assert!(store.commit_published_by_id(&alice, &pending.id).unwrap());
    assert_eq!(store.list_for_owner(&alice, 10).unwrap().len(), 2);
    assert_eq!(store.unread_count_for_owner(&alice).unwrap(), 2);
    assert!(store.mark_read_for_owner(&alice, &pending.id).unwrap());
    assert_eq!(store.unread_count_for_owner(&alice).unwrap(), 1);
}

#[test]
fn mark_run_read_matches_whitespace_run_ids_verbatim() {
    let mut store = CronInboxStore::open_in_memory(InboxLimits::default()).unwrap();
    let alice = InboxOwnerScope::from_validated_owner("p1", &tg_owner("c1", "alice")).unwrap();

    store
        .record_delivery(&alice, &req("j", "r", "plain"))
        .unwrap();
    store
        .record_delivery(&alice, &req("j", " r ", "padded"))
        .unwrap();

    assert!(store.mark_run_read_for_owner(&alice, "j", " r ").unwrap());
    assert_eq!(store.unread_count_for_owner(&alice).unwrap(), 1);

    let items = store.list_for_owner(&alice, 10).unwrap();
    let plain = items.iter().find(|i| i.run_id == "r").unwrap();
    let padded = items.iter().find(|i| i.run_id == " r ").unwrap();
    assert!(plain.unread && plain.read_at.is_none());
    assert!(!padded.unread && padded.read_at.is_some());
}

#[test]
fn identical_owner_job_and_run_stay_isolated_across_profiles_in_one_db() {
    let mut store = CronInboxStore::open_in_memory(InboxLimits::default()).unwrap();
    let owner = tg_owner("chat-same", "alice");
    let p1 = InboxOwnerScope::from_validated_owner("prof-1", &owner).unwrap();
    let p2 = InboxOwnerScope::from_validated_owner("prof-2", &owner).unwrap();

    let i1 = store
        .record_delivery(&p1, &req("j1", "r1", "from-p1"))
        .unwrap();
    let i2 = store
        .record_delivery(&p2, &req("j1", "r1", "from-p2"))
        .unwrap();
    assert_ne!(i1.id, i2.id);

    assert_eq!(store.list_for_owner(&p1, 10).unwrap()[0].output, "from-p1");
    assert_eq!(store.list_for_owner(&p2, 10).unwrap()[0].output, "from-p2");
    assert!(!store.mark_read_for_owner(&p2, &i1.id).unwrap());
    assert!(store.mark_run_read_for_owner(&p2, "j1", "r1").unwrap());
    assert_eq!(store.unread_count_for_owner(&p1).unwrap(), 1);
    assert_eq!(store.unread_count_for_owner(&p2).unwrap(), 0);
}

#[test]
fn concurrent_first_open_without_initial_connection_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("fresh-concurrent.db");
    let limits = InboxLimits {
        max_rows_per_owner: 5,
        max_rows_per_profile: 40,
        ..InboxLimits::default()
    };
    let barrier = Arc::new(Barrier::new(4));

    let mut handles = Vec::new();
    for worker in 0..4 {
        let path = db_path.clone();
        let gate = barrier.clone();
        handles.push(std::thread::spawn(move || {
            gate.wait();
            let mut store = CronInboxStore::open(&path, limits).unwrap();
            let scope = InboxOwnerScope::from_validated_owner(
                "prof",
                &tg_owner(&format!("fc-{worker}"), &format!("fu-{worker}")),
            )
            .unwrap();
            for i in 0..5 {
                store
                    .record_delivery(&scope, &req("first-open", &format!("r-{i}"), "ok"))
                    .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let store = CronInboxStore::open(&db_path, limits).unwrap();
    for worker in 0..4 {
        let scope = InboxOwnerScope::from_validated_owner(
            "prof",
            &tg_owner(&format!("fc-{worker}"), &format!("fu-{worker}")),
        )
        .unwrap();
        assert_eq!(store.list_for_owner(&scope, 20).unwrap().len(), 5);
    }
}

#[test]
fn retry_sqlite_busy_recovers_transient_busy_and_fails_on_exhaustion() {
    let mut attempts = 0usize;
    let ok = store::retry_sqlite_busy(|| {
        attempts += 1;
        if attempts == 1 {
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            ))
        } else {
            Ok(42usize)
        }
    })
    .unwrap();
    assert_eq!(ok, 42);
    assert_eq!(attempts, 2);

    let mut lock_attempts = 0usize;
    let exhausted = store::retry_sqlite_busy::<(), _>(|| {
        lock_attempts += 1;
        Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
            None,
        ))
    })
    .unwrap_err();
    assert!(matches!(exhausted, InboxError::Sqlite(_)));
    assert_eq!(lock_attempts, 16);

    let mut fatal_attempts = 0usize;
    let non_retryable = store::retry_sqlite_busy::<(), _>(|| {
        fatal_attempts += 1;
        Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            None,
        ))
    })
    .unwrap_err();
    assert!(matches!(non_retryable, InboxError::Sqlite(_)));
    assert_eq!(fatal_attempts, 1);
}
