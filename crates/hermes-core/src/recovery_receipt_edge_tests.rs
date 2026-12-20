use std::fs;

use super::super::*;
use tempfile::tempdir;

fn full_id(n: u64) -> String {
    format!("{n:0width$}", width = MAX_ID_LEN)
}

fn full_dispatch(
    journal: &WriteReceiptJournal,
    n: u64,
) -> Result<WriteReceiptRecord, RecoveryReceiptError> {
    let key = full_id(n);
    journal.record_dispatch(&key, &key, &key, &key, 1)
}

fn seed_dispatches(journal: &WriteReceiptJournal, reserve: u64, spare: u64) -> u64 {
    let template = full_dispatch(journal, 0).unwrap();
    let first = fs::metadata(journal.path()).unwrap().len();
    full_dispatch(journal, 1).unwrap();
    let step = fs::metadata(journal.path()).unwrap().len() - first;
    let count = (MAX_JOURNAL_BYTES - (first - step)) / (step + reserve) - spare;
    let mut records = journal.load_records().unwrap();
    for n in 2..count {
        let key = full_id(n);
        let mut record = template.clone();
        record.intent_id = key.clone();
        record.idempotency_key = key.clone();
        records.insert(key, record);
    }
    journal.save_records(records, 0).unwrap();
    count
}

#[test]
fn oversized_dispatch_preserves_every_readable_receipt() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "full").unwrap();
    let count = seed_dispatches(&journal, 0, 0);
    let before = fs::read(journal.path()).unwrap();
    assert!(matches!(
        full_dispatch(&journal, count),
        Err(RecoveryReceiptError::Io(_))
    ));
    assert_eq!(fs::read(journal.path()).unwrap(), before);
    assert_eq!(journal.inspect_unresolved().unwrap().len() as u64, count);
    let summary = "🦀".repeat(MAX_TEXT_CHARS);
    assert!(matches!(
        journal.record_confirmed(&full_id(0), &full_id(0), &summary, u64::MAX),
        Err(RecoveryReceiptError::Io(_))
    ));
    assert_eq!(fs::read(journal.path()).unwrap(), before);
    journal.record_confirmed(&full_id(0), "r", "", 2).unwrap();
}

#[test]
fn dispatch_leaves_room_for_all_outstanding_receipts() {
    let worst_inspect_ref = format!("receipt:{}:{}", full_id(0), full_id(1));
    assert_eq!(MAX_INSPECT_REF_LEN, worst_inspect_ref.len());

    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), &full_id(0)).unwrap();
    let len = || fs::metadata(journal.path()).unwrap().len();
    let next = seed_dispatches(&journal, MAX_OUTCOME_GROWTH, 1);
    full_dispatch(&journal, next).unwrap();
    let before = len();
    assert!(matches!(
        full_dispatch(&journal, next + 1),
        Err(RecoveryReceiptError::Io(_))
    ));
    assert_eq!(len(), before);

    let summary = "🦀".repeat(MAX_TEXT_CHARS);
    journal
        .record_confirmed(&full_id(0), &full_id(0), &summary, u64::MAX)
        .unwrap();
    assert!(len() - before <= MAX_OUTCOME_GROWTH);
    let before = len();
    journal
        .record_outcome_unknown(&full_id(1), &summary, u64::MAX)
        .unwrap();
    assert!(len() - before <= MAX_OUTCOME_GROWTH);
    let receipt = ExternalReceipt {
        receipt_id: full_id(1),
        idempotency_key: full_id(1),
        summary,
    };
    journal
        .reconcile_after_restart(&full_id(1), Some(receipt), u64::MAX)
        .unwrap();
    assert!(len() - before <= MAX_OUTCOME_GROWTH);

    journal
        .reconcile_after_restart(&full_id(2), None, u64::MAX)
        .unwrap();
    assert!(matches!(
        full_dispatch(&journal, next + 1),
        Err(RecoveryReceiptError::Io(_))
    ));
    journal.record_confirmed(&full_id(3), "r", "", 2).unwrap();
    full_dispatch(&journal, next + 1).unwrap();
}

#[test]
fn confirms_enforce_single_transition_and_idempotent_reconcile() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-03").unwrap();
    journal
        .record_dispatch("intent-1", "post_webhook", "idem-1", "hash-1", 10)
        .unwrap();
    let confirmed = journal
        .record_confirmed("intent-1", "rcpt-1", "delivered", 20)
        .unwrap();
    assert_eq!(
        confirmed.outcome,
        WriteOutcome::Confirmed {
            receipt_id: "rcpt-1".to_string(),
            summary: "delivered".to_string(),
            confirmed_at_ms: 20,
        }
    );
    let dup_err = journal
        .record_confirmed("intent-1", "rcpt-2", "dup", 30)
        .unwrap_err();
    assert!(matches!(
        dup_err,
        RecoveryReceiptError::InvalidTransition { .. }
    ));
    let nf_err = journal
        .record_confirmed("missing", "rcpt-2", "dup", 30)
        .unwrap_err();
    assert!(matches!(nf_err, RecoveryReceiptError::NotFound { .. }));
    let same = journal
        .reconcile_after_restart("intent-1", None, 40)
        .unwrap();
    assert_eq!(same, (confirmed, ReplayPolicy::DoNotReplay));
}

#[test]
fn reconcile_rejects_mismatched_key_and_missing_intent() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-03b").unwrap();
    journal
        .record_dispatch("intent-2", "post_webhook", "idem-2", "hash-2", 50)
        .unwrap();
    let mismatch = ExternalReceipt {
        receipt_id: "rcpt-wrong".to_string(),
        idempotency_key: "idem-other".to_string(),
        summary: "wrong".to_string(),
    };
    let key_err = journal
        .reconcile_after_restart("intent-2", Some(mismatch), 60)
        .unwrap_err();
    assert!(matches!(
        key_err,
        RecoveryReceiptError::ReceiptKeyMismatch { .. }
    ));
    let missing_err = journal
        .reconcile_after_restart("missing", None, 60)
        .unwrap_err();
    assert!(matches!(missing_err, RecoveryReceiptError::NotFound { .. }));
}

#[test]
fn validates_identifiers_and_text_bounds() {
    let root = tempdir().unwrap();
    let exact_id = "a".repeat(MAX_ID_LEN);
    assert!(validate_identifier("session_id", &exact_id).is_ok());
    assert!(validate_identifier("session_id", &format!("{exact_id}x")).is_err());
    for bad in [
        "",
        ".",
        "..",
        "../escape",
        "a/b",
        "a\\b",
        "bad\x1bid",
        "a b",
    ] {
        let err = WriteReceiptJournal::open(root.path(), bad).unwrap_err();
        assert!(matches!(
            err,
            RecoveryReceiptError::InvalidIdentifier { .. }
        ));
    }
    let exact_text = "x".repeat(MAX_TEXT_CHARS);
    assert_eq!(sanitize_bounded_text(&exact_text).len(), MAX_TEXT_CHARS);
    assert_eq!(
        sanitize_bounded_text(&format!("{exact_text}y")).len(),
        MAX_TEXT_CHARS
    );
    let journal = WriteReceiptJournal::open(root.path(), "sess-bad-id").unwrap();
    let bad_dispatch = journal
        .record_dispatch("../bad", "tool", "idem", "hash", 1)
        .unwrap_err();
    assert!(matches!(
        bad_dispatch,
        RecoveryReceiptError::InvalidIdentifier { .. }
    ));
}

#[test]
fn rejects_corrupt_unsupported_version_and_oversized_journals() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-04").unwrap();
    journal
        .record_dispatch("intent-1", "post_webhook", "idem-1", "hash-1", 10)
        .unwrap();

    let mut exact_payload = fs::read(journal.path()).unwrap();
    exact_payload.resize(MAX_JOURNAL_BYTES as usize, b' ');
    fs::write(journal.path(), &exact_payload).unwrap();
    assert_eq!(journal.inspect_unresolved().unwrap().len(), 1);
    assert!(check_journal_size(MAX_JOURNAL_BYTES).is_ok());
    assert!(check_journal_size(MAX_JOURNAL_BYTES + 1).is_err());

    fs::write(journal.path(), vec![b' '; (MAX_JOURNAL_BYTES as usize) + 1]).unwrap();
    assert!(matches!(
        journal.inspect_unresolved().unwrap_err(),
        RecoveryReceiptError::Io(_)
    ));
    fs::write(journal.path(), b"{not valid json").unwrap();
    assert!(matches!(
        journal.inspect_unresolved().unwrap_err(),
        RecoveryReceiptError::CorruptJournal(_)
    ));
    fs::write(journal.path(), br#"{"version":99,"records":{}}"#).unwrap();
    assert!(matches!(
        journal.inspect_unresolved().unwrap_err(),
        RecoveryReceiptError::CorruptJournal(_)
    ));
}

#[test]
fn directory_targets_and_blocked_parents_clean_up_and_fail_closed() {
    let root = tempdir().unwrap();
    let dir_journal = WriteReceiptJournal::open(root.path(), "dir-target").unwrap();
    fs::create_dir_all(dir_journal.path()).unwrap();
    assert!(matches!(
        dir_journal.inspect_unresolved().unwrap_err(),
        RecoveryReceiptError::Io(msg) if msg.contains("must be a regular non-symlink file")
    ));
    assert!(matches!(
        dir_journal.save_records(BTreeMap::new(), 0).unwrap_err(),
        RecoveryReceiptError::Io(_)
    ));
    let leftover = fs::read_dir(dir_journal.path().parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
    assert!(!leftover);

    let blocked_root = tempdir().unwrap();
    fs::write(blocked_root.path().join("sessions"), b"not-a-dir").unwrap();
    let blocked = WriteReceiptJournal::open(blocked_root.path(), "sess-blocked").unwrap();
    assert!(matches!(
        blocked.inspect_unresolved(),
        Err(RecoveryReceiptError::Io(msg)) if msg == "invalid receipt journal directory"
    ));
    #[cfg(unix)]
    assert!(matches!(
        blocked.load_records(),
        Err(RecoveryReceiptError::Io(_))
    ));
    assert!(matches!(
        blocked
            .record_dispatch("intent-z", "tool", "idem-z", "hash-z", 1)
            .unwrap_err(),
        RecoveryReceiptError::Io(_)
    ));
}

#[cfg(unix)]
#[test]
fn rejects_symlink_journal_file_on_unix() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "symlink-sess").unwrap();
    let parent = journal.path().parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    let outside = root.path().join("outside.json");
    fs::write(&outside, br#"{"version":1,"records":{}}"#).unwrap();
    std::os::unix::fs::symlink(&outside, journal.path()).unwrap();
    assert!(matches!(
        journal.inspect_unresolved().unwrap_err(),
        RecoveryReceiptError::Io(_)
    ));

    let perm_journal = WriteReceiptJournal::open(root.path(), "perm-sess").unwrap();
    perm_journal
        .record_dispatch("intent-p", "tool", "idem-p", "hash-p", 1)
        .unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(perm_journal.path().parent().unwrap()), 0o700);
    assert_eq!(mode(perm_journal.path()), 0o600);
}

#[test]
fn get_record_handles_missing_present_and_error_states() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-lookup").unwrap();

    assert_eq!(journal.get_record("intent-1").unwrap(), None);
    assert!(matches!(
        journal.get_record("../bad").unwrap_err(),
        RecoveryReceiptError::InvalidIdentifier { .. }
    ));

    let in_flight = journal
        .record_dispatch("intent-1", "send_message", "idem-1", "hash-1", 10)
        .unwrap();
    assert_eq!(journal.get_record("intent-1").unwrap(), Some(in_flight));
    assert_eq!(journal.get_record("absent").unwrap(), None);

    let confirmed = journal
        .record_confirmed("intent-1", "rcpt-1", "sent", 20)
        .unwrap();
    assert_eq!(journal.get_record("intent-1").unwrap(), Some(confirmed));

    let blocked_root = tempdir().unwrap();
    fs::write(blocked_root.path().join("sessions"), b"not-a-dir").unwrap();
    let blocked = WriteReceiptJournal::open(blocked_root.path(), "sess-blocked").unwrap();
    assert!(matches!(
        blocked.get_record("intent-1").unwrap_err(),
        RecoveryReceiptError::Io(_)
    ));
}

#[test]
fn record_outcome_unknown_validates_transitions_and_sanitizes_reason() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-unknown").unwrap();

    journal
        .record_dispatch("intent-1", "send_message", "idem-1", "hash-1", 10)
        .unwrap();
    let unknown = journal
        .record_outcome_unknown("intent-1", "  timeout\x1b[0m after send  ", 20)
        .unwrap();
    assert_eq!(
        unknown.outcome,
        WriteOutcome::OutcomeUnknown {
            reason: "timeout[0m after send".to_string(),
            inspect_ref: "receipt:sess-unknown:intent-1".to_string(),
            marked_at_ms: 20,
        }
    );
    assert_eq!(journal.get_record("intent-1").unwrap(), Some(unknown));
    let inv = journal
        .record_outcome_unknown("intent-1", "second", 30)
        .unwrap_err();
    assert!(matches!(
        inv,
        RecoveryReceiptError::InvalidTransition { .. }
    ));
    let nf = journal
        .record_outcome_unknown("missing", "nope", 30)
        .unwrap_err();
    assert!(matches!(nf, RecoveryReceiptError::NotFound { .. }));
    let bad = journal
        .record_outcome_unknown("bad/id", "nope", 30)
        .unwrap_err();
    assert!(matches!(
        bad,
        RecoveryReceiptError::InvalidIdentifier { .. }
    ));
}

#[test]
fn record_outcome_unknown_uses_fallback_for_blank_reason() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-unknown-fb").unwrap();
    journal
        .record_dispatch("intent-2", "write_file", "idem-2", "hash-2", 40)
        .unwrap();
    let fallback = journal
        .record_outcome_unknown("intent-2", " \x07\n\t ", 50)
        .unwrap();
    assert_eq!(
        fallback.outcome,
        WriteOutcome::OutcomeUnknown {
            reason: "external write outcome unknown".to_string(),
            inspect_ref: "receipt:sess-unknown-fb:intent-2".to_string(),
            marked_at_ms: 50,
        }
    );
}

#[test]
fn cached_confirmed_result_round_trips_and_enforces_bounds() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-cache").unwrap();
    assert_eq!(journal.load_confirmed_result("intent-1").unwrap(), None);

    let exact_body = "a".repeat(MAX_CACHED_RESULT_BYTES);
    journal
        .record_dispatch("intent-1", "write_file", "idem-1", "hash-1", 10)
        .unwrap();
    journal
        .record_confirmed_with_result("intent-1", "ok-1", "done", Some(&exact_body), 20)
        .unwrap();
    assert_eq!(
        journal
            .load_confirmed_result("intent-1")
            .unwrap()
            .as_deref(),
        Some(exact_body.as_str())
    );
    assert_eq!(journal.load_confirmed_result("absent").unwrap(), None);

    let oversized = "b".repeat(MAX_CACHED_RESULT_BYTES + 1);
    journal
        .record_dispatch("intent-2", "write_file", "idem-2", "hash-2", 30)
        .unwrap();
    journal
        .record_confirmed_with_result("intent-2", "ok-2", "big", Some(&oversized), 40)
        .unwrap();
    assert_eq!(journal.load_confirmed_result("intent-2").unwrap(), None);
}

#[test]
fn cached_confirmed_result_rejects_corrupt_oversized_and_blocked_paths() {
    let root = tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-cache-err").unwrap();
    journal
        .record_dispatch("intent-1", "write_file", "idem-1", "hash-1", 10)
        .unwrap();
    let cache_path = journal.cached_result_path("intent-1");
    fs::create_dir(&cache_path).unwrap();
    assert!(matches!(
        journal.record_confirmed_with_result("intent-1", "ok-1", "s", Some("hi"), 20),
        Err(RecoveryReceiptError::Io(_))
    ));
    assert!(matches!(
        journal.load_confirmed_result("intent-1"),
        Err(RecoveryReceiptError::Io(_))
    ));
    fs::remove_dir(&cache_path).unwrap();

    fs::write(&cache_path, vec![b'x'; MAX_CACHED_RESULT_BYTES + 1]).unwrap();
    assert!(matches!(
        journal.load_confirmed_result("intent-1"),
        Err(RecoveryReceiptError::Io(_))
    ));
    fs::write(&cache_path, [0xff, 0xfe]).unwrap();
    assert!(matches!(
        journal.load_confirmed_result("intent-1"),
        Err(RecoveryReceiptError::CorruptJournal(_))
    ));
    assert!(matches!(
        journal.load_confirmed_result("../bad"),
        Err(RecoveryReceiptError::InvalidIdentifier { .. })
    ));

    let blocked_root = tempdir().unwrap();
    fs::write(blocked_root.path().join("sessions"), b"not-a-dir").unwrap();
    let blocked = WriteReceiptJournal::open(blocked_root.path(), "sess-blocked").unwrap();
    assert!(matches!(
        blocked.load_confirmed_result("intent-1"),
        Err(RecoveryReceiptError::Io(_))
    ));
}
