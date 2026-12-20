use std::path::Path;

use rusqlite::Connection;

use super::*;

pub(super) fn tg_owner(chat: &str, user: &str) -> CronJobOwner {
    CronJobOwner {
        platform: "telegram".into(),
        chat_id: Some(chat.into()),
        user_id: Some(user.into()),
        tool_scope: vec!["read_file".into()],
    }
}

pub(super) fn req(job_id: &str, run_id: &str, output: &str) -> InboxDeliveryRequest {
    InboxDeliveryRequest {
        job_id: job_id.into(),
        job_name: Some(format!("job-{job_id}")),
        run_id: run_id.into(),
        session_id: Some("sess-1".into()),
        kind: InboxItemKind::Result,
        output: output.into(),
    }
}

#[test]
fn rejects_owner_spoofing_unknown_platforms_and_bad_segments() {
    let local = CronJobOwner::local_cli(vec![]);
    let local_scope = InboxOwnerScope::from_validated_owner("default", &local).unwrap();
    assert_eq!(local_scope.profile_id(), "default");
    assert_eq!(local_scope.owner_key(), "local_cli");

    let spoofed_local = CronJobOwner {
        platform: "local_cli".into(),
        chat_id: Some("c1".into()),
        user_id: None,
        tool_scope: vec![],
    };
    assert!(InboxOwnerScope::from_validated_owner("default", &spoofed_local).is_err());

    let unknown_plat = CronJobOwner {
        platform: "custom_unknown".into(),
        chat_id: Some("c1".into()),
        user_id: Some("u1".into()),
        tool_scope: vec![],
    };
    let err = InboxOwnerScope::from_validated_owner("default", &unknown_plat).unwrap_err();
    assert!(err.to_string().contains("unknown inbox owner platform"));

    let no_chat = CronJobOwner {
        platform: "telegram".into(),
        chat_id: None,
        user_id: Some("u1".into()),
        tool_scope: vec![],
    };
    assert!(InboxOwnerScope::from_validated_owner("default", &no_chat).is_err());

    let no_user = CronJobOwner {
        platform: "telegram".into(),
        chat_id: Some("c1".into()),
        user_id: None,
        tool_scope: vec![],
    };
    assert!(InboxOwnerScope::from_validated_owner("default", &no_user).is_err());

    assert!(InboxOwnerScope::from_validated_owner("bad\nprofile", &local).is_err());
    assert!(InboxOwnerScope::from_validated_owner("bad*", &local).is_err());
    assert!(InboxOwnerScope::from_validated_owner("bad:p", &local).is_err());
}

#[test]
fn enforces_owner_row_isolation_and_profile_row_quota() {
    let limits = InboxLimits {
        max_preview_bytes: 16,
        max_output_bytes: 64,
        max_rows_per_owner: 2,
        max_bytes_per_owner: 1024,
        max_rows_per_profile: 3,
        max_bytes_per_profile: 2048,
    };
    let mut store = CronInboxStore::open_in_memory(limits).unwrap();
    let alice = InboxOwnerScope::from_validated_owner("p1", &tg_owner("chat-a", "alice")).unwrap();
    let bob = InboxOwnerScope::from_validated_owner("p1", &tg_owner("chat-b", "bob")).unwrap();

    let a1 = store
        .record_delivery(&alice, &req("j1", "r1", "alice-1"))
        .unwrap();
    let a2 = store
        .record_delivery(&alice, &req("j1", "r2", "alice-2"))
        .unwrap();
    let a3 = store
        .record_delivery(&alice, &req("j1", "r3", "alice-3"))
        .unwrap();
    let alice_items = store.list_for_owner(&alice, 10).unwrap();
    assert_eq!(alice_items.len(), 2);
    assert_eq!(alice_items[0].id, a3.id);
    assert_eq!(alice_items[1].id, a2.id);
    assert_ne!(a1.id, a2.id);

    assert!(store.list_for_owner(&bob, 10).unwrap().is_empty());
    assert!(!store.mark_read_for_owner(&bob, &a3.id).unwrap());
    assert_eq!(store.unread_count_for_owner(&alice).unwrap(), 2);
    assert!(store.mark_read_for_owner(&alice, &a3.id).unwrap());
    assert_eq!(store.unread_count_for_owner(&alice).unwrap(), 1);

    let _b1 = store
        .record_delivery(&bob, &req("j2", "r1", "bob-1"))
        .unwrap();
    let err = store
        .record_delivery(&bob, &req("j2", "r2", "bob-2"))
        .unwrap_err();
    assert!(matches!(err, InboxError::ProfileQuotaExceeded));
    assert!(err.to_string().contains("profile inbox quota exceeded"));
    assert_eq!(store.list_for_owner(&alice, 10).unwrap().len(), 2);
    assert_eq!(store.list_for_owner(&bob, 10).unwrap().len(), 1);
}

#[test]
fn enforces_byte_quotas_and_zero_row_limit_without_cross_owner_eviction() {
    let zero_limits = InboxLimits {
        max_rows_per_owner: 0,
        ..InboxLimits::default()
    };
    let mut zero_store = CronInboxStore::open_in_memory(zero_limits).unwrap();
    let local =
        InboxOwnerScope::from_validated_owner("p1", &CronJobOwner::local_cli(vec![])).unwrap();
    assert!(matches!(
        zero_store.record_delivery(&local, &req("j0", "r0", "hi")),
        Err(InboxError::ProfileQuotaExceeded)
    ));

    let limits = InboxLimits {
        max_preview_bytes: 10,
        max_output_bytes: 20,
        max_rows_per_owner: 10,
        max_bytes_per_owner: 25,
        max_rows_per_profile: 10,
        max_bytes_per_profile: 35,
    };
    let mut store = CronInboxStore::open_in_memory(limits).unwrap();
    let alice = InboxOwnerScope::from_validated_owner("p1", &tg_owner("c1", "a")).unwrap();
    let bob = InboxOwnerScope::from_validated_owner("p1", &tg_owner("c2", "b")).unwrap();

    // Single item (truncated to 20 + 10 = 30 bytes) exceeds max_bytes_per_owner (25).
    let huge = "x".repeat(40);
    assert!(matches!(
        store.record_delivery(&alice, &req("j1", "big", &huge)),
        Err(InboxError::ProfileQuotaExceeded)
    ));

    // Owner byte cap (25) prunes Alice's oldest 20-byte entry when adding another 20-byte entry.
    store
        .record_delivery(&alice, &req("j1", "r1", "0123456789"))
        .unwrap();
    store
        .record_delivery(&alice, &req("j1", "r2", "abcdefghij"))
        .unwrap();
    assert_eq!(store.list_for_owner(&alice, 10).unwrap().len(), 1);

    // Profile byte cap (35) allows Bob's first 10-byte entry (total 30), then rejects his second (40 > 35) without evicting Alice.
    store
        .record_delivery(&bob, &req("j2", "r1", "bob-1"))
        .unwrap();
    assert!(matches!(
        store.record_delivery(&bob, &req("j2", "r2", "bob-2")),
        Err(InboxError::ProfileQuotaExceeded)
    ));
    assert_eq!(store.list_for_owner(&alice, 10).unwrap().len(), 1);
    assert_eq!(store.list_for_owner(&bob, 10).unwrap().len(), 1);
}

#[test]
fn crash_restart_replay_deduplicates_and_truncates_utf8_mid_char() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("nested").join("inbox.db");
    let local =
        InboxOwnerScope::from_validated_owner("default", &CronJobOwner::local_cli(vec![])).unwrap();
    let other = InboxOwnerScope::from_validated_owner("default", &tg_owner("c9", "u9")).unwrap();

    // Prefix 'a' (1 byte) + 100 4-byte emoji forces non-char-boundary rewind at 280 bytes.
    let payload = format!("a{}", "🔥".repeat(100));
    let first_id = {
        let mut store = CronInboxStore::open(&db_path, InboxLimits::default()).unwrap();
        let mut delivery = req("job-crash", "run-42", &payload);
        delivery.kind = InboxItemKind::Error;
        let pending = store.begin_pending_publication(&local, &delivery).unwrap();
        assert_eq!(pending.status, PublicationStatus::Pending);
        assert_eq!(pending.kind, InboxItemKind::Error);
        assert!(pending.preview.len() < InboxLimits::default().max_preview_bytes);
        assert_eq!(
            store.pending_publications_for_owner(&local).unwrap().len(),
            1
        );
        pending.id
    };

    let mut reopened = CronInboxStore::open(&db_path, InboxLimits::default()).unwrap();
    let replayed = reopened
        .begin_pending_publication(&local, &req("job-crash", "run-42", "duplicate"))
        .unwrap();
    assert_eq!(replayed.id, first_id);
    assert!(!reopened
        .commit_published(&other, "job-crash", "run-42")
        .unwrap());
    assert!(reopened
        .commit_published(&local, "job-crash", "run-42")
        .unwrap());
    assert!(reopened
        .pending_publications_for_owner(&local)
        .unwrap()
        .is_empty());
    let items = reopened.list_for_owner(&local, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].status, PublicationStatus::Published);

    let err = reopened
        .record_delivery(&local, &req("", "r1", "x"))
        .unwrap_err();
    assert!(err.to_string().contains("job_id and run_id"));
}

#[test]
fn detects_corrupted_rows_and_open_io_or_sqlite_errors() {
    store::ensure_parent_dir(Path::new("bare-inbox.db")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let parent_file = dir.path().join("not-a-dir");
    std::fs::write(&parent_file, "file").unwrap();
    let io_err = CronInboxStore::open(&parent_file.join("inbox.db"), InboxLimits::default())
        .err()
        .unwrap();
    assert!(io_err.to_string().contains("inbox I/O error"));

    let sqlite_err = CronInboxStore::open(dir.path(), InboxLimits::default())
        .err()
        .unwrap();
    assert!(sqlite_err.to_string().contains("sqlite inbox error"));

    let db_path = dir.path().join("corrupt.db");
    let scope =
        InboxOwnerScope::from_validated_owner("default", &CronJobOwner::local_cli(vec![])).unwrap();
    let mut store = CronInboxStore::open(&db_path, InboxLimits::default()).unwrap();
    store
        .record_delivery(&scope, &req("j1", "r1", "ok"))
        .unwrap();
    drop(store);

    let raw = Connection::open(&db_path).unwrap();
    raw.execute("UPDATE cron_inbox SET kind = 'bogus'", [])
        .unwrap();
    let reopened = CronInboxStore::open(&db_path, InboxLimits::default()).unwrap();
    let kind_err = reopened.list_for_owner(&scope, 5).unwrap_err();
    assert!(kind_err.to_string().contains("unknown inbox kind"));

    raw.execute(
        "UPDATE cron_inbox SET kind = 'result', status = 'bogus'",
        [],
    )
    .unwrap();
    let status_err = reopened.list_for_owner(&scope, 5).unwrap_err();
    assert!(status_err
        .to_string()
        .contains("unknown publication status"));
}

#[test]
fn concurrent_multi_thread_floods_stay_isolated_and_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("concurrent.db");
    let limits = InboxLimits {
        max_rows_per_owner: 10,
        max_rows_per_profile: 40,
        ..InboxLimits::default()
    };
    let _init = CronInboxStore::open(&db_path, limits).unwrap();

    let mut handles = Vec::new();
    for worker in 0..4 {
        let path = db_path.clone();
        handles.push(std::thread::spawn(move || {
            let mut store = CronInboxStore::open(&path, limits).unwrap();
            let scope = InboxOwnerScope::from_validated_owner(
                "prof",
                &tg_owner(&format!("c-{worker}"), &format!("u-{worker}")),
            )
            .unwrap();
            for i in 0..15 {
                store
                    .record_delivery(&scope, &req("flood", &format!("r-{i}"), "ok"))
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
            &tg_owner(&format!("c-{worker}"), &format!("u-{worker}")),
        )
        .unwrap();
        assert_eq!(store.list_for_owner(&scope, 50).unwrap().len(), 10);
    }
}

#[test]
fn cursor_pagination_walks_pages_and_blocks_cross_owner_cursor() {
    let mut store = CronInboxStore::open_in_memory(InboxLimits::default()).unwrap();
    let owner_a = InboxOwnerScope::from_validated_owner("prof", &tg_owner("c1", "u1")).unwrap();
    let owner_b = InboxOwnerScope::from_validated_owner("prof", &tg_owner("c2", "u2")).unwrap();

    let r1 = store
        .record_delivery(&owner_a, &req("daily", "run-1", "first"))
        .unwrap();
    let r2 = store
        .record_delivery(&owner_a, &req("daily", "run-2", "second"))
        .unwrap();
    let r3 = store
        .record_delivery(&owner_a, &req("daily", "run-3", "third"))
        .unwrap();
    let b1 = store
        .record_delivery(&owner_b, &req("other", "run-b", "b"))
        .unwrap();

    assert!(store
        .list_page_for_owner(&owner_a, None, 0)
        .unwrap()
        .items
        .is_empty());
    let page1 = store.list_page_for_owner(&owner_a, None, 2).unwrap();
    assert_eq!(
        (page1.items[0].id.as_str(), page1.items[1].id.as_str()),
        (r3.id.as_str(), r2.id.as_str())
    );
    let page2 = store
        .list_page_for_owner(&owner_a, page1.next_cursor.as_deref(), 2)
        .unwrap();
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items[0].id, r1.id);
    assert!(page2.next_cursor.is_none());
    assert!(store
        .list_page_for_owner(&owner_a, Some(&b1.id), 2)
        .unwrap()
        .items
        .is_empty());
}

#[test]
fn per_run_read_receipts_preserve_rows_at_capacity() {
    let limits = InboxLimits {
        max_rows_per_owner: 3,
        max_rows_per_profile: 6,
        ..InboxLimits::default()
    };
    let mut store = CronInboxStore::open_in_memory(limits).unwrap();
    let owner_a = InboxOwnerScope::from_validated_owner("prof", &tg_owner("c1", "u1")).unwrap();
    let owner_b = InboxOwnerScope::from_validated_owner("prof", &tg_owner("c2", "u2")).unwrap();

    for idx in 1..=3 {
        store
            .record_delivery(&owner_a, &req("daily", &format!("run-{idx}"), "entry"))
            .unwrap();
    }
    assert!(!store
        .mark_run_read_for_owner(&owner_b, "daily", "run-2")
        .unwrap());
    assert!(store
        .mark_run_read_for_owner(&owner_a, "daily", "run-2")
        .unwrap());
    assert_eq!(store.unread_count_for_owner(&owner_a).unwrap(), 2);
    let all = store.list_for_owner(&owner_a, 10).unwrap();
    assert_eq!(all.len(), 3);
    assert!(all
        .iter()
        .find(|i| i.run_id == "run-2")
        .unwrap()
        .read_at
        .is_some());
}

#[test]
fn open_skips_mkdir_when_path_has_no_parent_directory() {
    let store = CronInboxStore::open(Path::new(":memory:"), InboxLimits::default()).unwrap();
    let scope =
        InboxOwnerScope::from_validated_owner("p1", &CronJobOwner::local_cli(vec![])).unwrap();
    assert!(store.list_for_owner(&scope, 5).unwrap().is_empty());
}
