use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use hermes_tools::git_checkpoint::{CheckpointError, CheckpointLimits, DiffStatus};

use super::{
    ensure_dir_durable, is_guaranteed_pre_mutation_error, load_existing_index_if_present,
    remove_journal_durable, validate_journal_against_persisted_index, write_index_atomic,
    PersistedRevertBinding, RecoveryAction, RevertJournal, RevertJournalState,
    TurnCheckpointCoordinator, TurnCheckpointError,
};

pub(super) fn bind_pending_journal_for_test(
    coord: &TurnCheckpointCoordinator,
    journal: &RevertJournal,
) {
    let raw = fs::read_to_string(coord.manifest_path()).expect("read manifest");
    let mut idx: super::journal::PersistedCheckpointIndex =
        serde_json::from_str(&raw).expect("parse manifest");
    idx.active_revert = Some(super::journal::PersistedRevertBinding {
        target_turn_id: journal.target_turn_id.clone(),
        backup_ref_name: journal.pre_revert_backup.ref_name.clone(),
        backup_commit_oid: journal.pre_revert_backup.commit_oid.clone(),
        backup_tree_oid: journal.pre_revert_backup.tree_oid.clone(),
        effective_paths: journal.effective_paths.clone(),
        stage: journal.state,
    });
    fs::write(
        coord.manifest_path(),
        serde_json::to_vec(&idx).expect("manifest json"),
    )
    .expect("write manifest");
    fs::write(
        coord.journal_path(),
        serde_json::to_vec(journal).expect("journal json"),
    )
    .expect("write journal");
}

pub(super) fn init_git_repo(dir: &Path) {
    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test User"],
        &["config", "commit.gpgsign", "false"],
    ] {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git init/config");
        assert!(out.status.success(), "{:?}", out);
    }
    fs::write(dir.join("notes.txt"), "v1\n").expect("write v1");
    for args in [&["add", "."][..], &["commit", "-m", "init"]] {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git add/commit");
        assert!(out.status.success(), "{:?}", out);
    }
}

#[test]
fn capture_diff_and_coordinated_revert_restore_workspace_and_history() {
    let repo = tempfile::tempdir().expect("repo tempdir");
    let journals = tempfile::tempdir().expect("journal tempdir");
    init_git_repo(repo.path());

    let mut coord = TurnCheckpointCoordinator::new(
        repo.path(),
        journals.path(),
        "sess-1",
        CheckpointLimits::default(),
    )
    .expect("coordinator");

    coord
        .capture_turn_checkpoint("turn-1", 2, &[])
        .expect("turn-1");
    fs::write(repo.path().join("notes.txt"), "v2\n").expect("write v2");
    fs::write(repo.path().join("added.txt"), "new\n").expect("write added");
    coord
        .capture_turn_checkpoint("turn-2", 4, &[PathBuf::from("added.txt")])
        .expect("turn-2");
    assert_eq!(coord.entries().len(), 2);
    assert!(coord.list_persisted_refs().expect("refs").len() >= 2);

    let diff = coord.diff_turns("turn-1", "turn-2").expect("diff");
    assert!(diff
        .iter()
        .any(|d| d.path == "notes.txt" && d.status == DiffStatus::Modified));
    assert!(diff
        .iter()
        .any(|d| d.path == "added.txt" && d.status == DiffStatus::Added));

    let mut history_len = 4usize;
    let outcome = coord
        .revert_to_turn("turn-1", 0, None, None, |target_len| {
            history_len = target_len;
            Ok(())
        })
        .expect("revert succeeds");
    assert_eq!(outcome.target_turn_id, "turn-1");
    assert_eq!(outcome.truncated_to_messages, 2);
    assert_eq!(history_len, 2);
    assert_eq!(
        fs::read_to_string(repo.path().join("notes.txt")).expect("read"),
        "v1\n"
    );
    assert!(!repo.path().join("added.txt").exists());
    assert!(!coord.journal_path().exists());
    assert_eq!(coord.entries().len(), 1);
}

#[test]
fn enforces_guards_locks_ownership_and_crash_recovery() {
    let repo = tempfile::tempdir().expect("repo tempdir");
    let journals = tempfile::tempdir().expect("journal tempdir");
    init_git_repo(repo.path());

    assert!(matches!(
        TurnCheckpointCoordinator::new(
            repo.path(),
            journals.path(),
            "../bad",
            CheckpointLimits::default()
        ),
        Err(TurnCheckpointError::InvalidIdentifier(_))
    ));

    let mut coord = TurnCheckpointCoordinator::new(
        repo.path(),
        journals.path(),
        "sess-2",
        CheckpointLimits::default(),
    )
    .expect("coordinator");
    assert!(coord
        .recover_interrupted_revert(0, |_| Ok(()))
        .expect("no journal")
        .is_none());
    assert!(matches!(
        coord.recover_interrupted_revert(1, |_| Ok(())),
        Err(TurnCheckpointError::ActiveToolCalls(1))
    ));

    assert!(matches!(
        coord.capture_turn_checkpoint("../bad", 1, &[]),
        Err(TurnCheckpointError::InvalidIdentifier(_))
    ));
    assert!(matches!(
        coord.capture_turn_checkpoint("sys-backup-1", 1, &[]),
        Err(TurnCheckpointError::InvalidIdentifier(_))
    ));
    coord
        .capture_turn_checkpoint("turn-1", 4, &[])
        .expect("turn-1");
    assert!(matches!(
        coord.capture_turn_checkpoint("turn-1", 6, &[]),
        Err(TurnCheckpointError::DuplicateTurn(_))
    ));
    assert!(matches!(
        coord.capture_turn_checkpoint("turn-2", 2, &[]),
        Err(TurnCheckpointError::NonMonotonicHistory { .. })
    ));
    assert!(matches!(
        coord.diff_turns("missing", "turn-1"),
        Err(TurnCheckpointError::UnknownTurn(_))
    ));
    assert!(matches!(
        coord.diff_turns("turn-1", "missing"),
        Err(TurnCheckpointError::UnknownTurn(_))
    ));
    assert!(matches!(
        coord.revert_to_turn("turn-1", 1, None, None, |_| Ok(())),
        Err(TurnCheckpointError::ActiveToolCalls(1))
    ));
    assert!(matches!(
        coord.revert_to_turn("missing", 0, None, None, |_| Ok(())),
        Err(TurnCheckpointError::UnknownTurn(_))
    ));

    // OS-backed exclusive lock prevents concurrent revert/recovery whilst auto-releasing on drop/crash.
    let held_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(coord.lock_path())
        .expect("open lock");
    held_lock.try_lock().expect("acquire external OS lock");
    assert!(matches!(
        coord.revert_to_turn("turn-1", 0, None, None, |_| Ok(())),
        Err(TurnCheckpointError::OperationInProgress(_))
    ));
    held_lock.unlock().expect("explicitly unlock held_lock");
    drop(held_lock);

    // Failed history truncation leaves WorkspaceRestored journal; recovery truncates BOTH history and entries.
    fs::write(repo.path().join("notes.txt"), "v2\n").expect("write v2");
    coord
        .capture_turn_checkpoint("turn-2", 6, &[])
        .expect("turn-2");
    let turn1_rec = coord.entries()[0].record.clone();
    let turn2_rec = coord.entries()[1].record.clone();
    let err = coord
        .revert_to_turn("turn-1", 0, None, None, |_| Err("db locked".into()))
        .expect_err("truncation failure returns error");
    assert!(matches!(
        err,
        TurnCheckpointError::HistoryTruncationFailed(_)
    ));
    assert!(coord.journal_path().exists());
    assert!(matches!(
        coord.revert_to_turn("turn-1", 0, None, None, |_| Ok(())),
        Err(TurnCheckpointError::UnresolvedJournal(_))
    ));
    assert!(matches!(
        coord.capture_turn_checkpoint("turn-3", 8, &[]),
        Err(TurnCheckpointError::UnresolvedJournal(_))
    ));

    let mut recovered_len = 6usize;
    let action = coord
        .recover_interrupted_revert(0, |n| {
            recovered_len = n;
            Ok(())
        })
        .expect("recovery succeeds");
    assert_eq!(
        action,
        Some(RecoveryAction::CompletedHistoryTruncation { message_count: 4 })
    );
    assert_eq!(recovered_len, 4);
    assert_eq!(coord.entries().len(), 1);
    assert!(coord.diff_turns("turn-1", "turn-2").is_err());

    // Explicit-path Pending journal recovers ONLY its recorded effective_paths (unrelated file untouched).
    fs::write(repo.path().join("unrelated.txt"), "keep\n").expect("write unrelated");
    let pending_journal = RevertJournal {
        session_id: "sess-2".into(),
        target_turn_id: "turn-1".into(),
        target_message_count: 4,
        effective_paths: vec![PathBuf::from("notes.txt")],
        target_record: turn1_rec.clone(),
        pre_revert_backup: turn2_rec.clone(),
        state: RevertJournalState::Pending,
    };
    // Unbound Pending journal (lacking persisted active_revert) fails closed.
    fs::write(
        coord.journal_path(),
        serde_json::to_vec(&pending_journal).expect("json"),
    )
    .expect("write unbound pending");
    assert!(matches!(
        coord.recover_interrupted_revert(0, |_| Ok(())),
        Err(TurnCheckpointError::JournalOwnershipMismatch(_))
    ));

    // Bound Pending journal rolls back cleanly and clears active_revert.
    bind_pending_journal_for_test(&coord, &pending_journal);
    assert!(matches!(
        coord
            .recover_interrupted_revert(0, |_| Ok(()))
            .expect("pending recovery"),
        Some(RecoveryAction::RolledBackPending { .. })
    ));
    assert_eq!(
        fs::read_to_string(repo.path().join("notes.txt")).expect("read"),
        "v2\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("unrelated.txt")).expect("read"),
        "keep\n"
    );

    // Ownership mismatch rejected without deleting journal.
    let mut foreign = pending_journal.clone();
    foreign.session_id = "other-session".into();
    fs::write(
        coord.journal_path(),
        serde_json::to_vec(&foreign).expect("json"),
    )
    .expect("write");
    assert!(matches!(
        coord.recover_interrupted_revert(0, |_| Ok(())),
        Err(TurnCheckpointError::JournalOwnershipMismatch(_))
    ));
    assert!(coord.journal_path().exists());

    let mut diff_wt = pending_journal.clone();
    diff_wt.target_record.worktree_root = PathBuf::from("/other/worktree");
    diff_wt.pre_revert_backup.worktree_root = PathBuf::from("/other/worktree");
    fs::write(
        coord.journal_path(),
        serde_json::to_vec(&diff_wt).expect("json"),
    )
    .expect("write");
    assert!(matches!(
        coord.recover_interrupted_revert(0, |_| Ok(())),
        Err(TurnCheckpointError::JournalOwnershipMismatch(_))
    ));

    let mut wrong_turn_id = pending_journal.clone();
    wrong_turn_id.target_turn_id = "turn-other".into();
    fs::write(
        coord.journal_path(),
        serde_json::to_vec(&wrong_turn_id).expect("json"),
    )
    .expect("write");
    assert!(matches!(
        coord.recover_interrupted_revert(0, |_| Ok(())),
        Err(TurnCheckpointError::JournalOwnershipMismatch(_))
    ));

    let mut wrong_msg_count = pending_journal.clone();
    wrong_msg_count.target_message_count = 99;
    fs::write(
        coord.journal_path(),
        serde_json::to_vec(&wrong_msg_count).expect("json"),
    )
    .expect("write");
    assert!(matches!(
        coord.recover_interrupted_revert(0, |_| Ok(())),
        Err(TurnCheckpointError::JournalOwnershipMismatch(_))
    ));

    // Stale Completed/Aborted journals are cleaned up.
    for state in [RevertJournalState::Completed, RevertJournalState::Aborted] {
        let mut stale = pending_journal.clone();
        stale.state = state;
        fs::write(
            coord.journal_path(),
            serde_json::to_vec(&stale).expect("json"),
        )
        .expect("write");
        assert_eq!(
            coord
                .recover_interrupted_revert(0, |_| Ok(()))
                .expect("clean"),
            Some(RecoveryAction::CleanedStaleJournal)
        );
    }

    // Pre-mutation drift rejection (expected tree differs from workspace) aborts and cleans
    // the journal without requiring subsequent rollback.
    let drift_res = coord.revert_to_turn(
        "turn-1",
        0,
        Some(&pending_journal.target_record.tree_oid),
        Some(&[PathBuf::from("notes.txt")]),
        |_| Ok(()),
    );
    assert!(
        matches!(drift_res, Err(TurnCheckpointError::Checkpoint(_))),
        "expected Checkpoint error on pre-mutation drift, got {drift_res:?}"
    );
    assert!(!coord.journal_path().exists());
    assert_eq!(
        coord
            .recover_interrupted_revert(0, |_| Ok(()))
            .expect("no recovery after pre-mutation drift"),
        None
    );

    // Malformed journal JSON & Display formatting coverage.
    fs::write(coord.journal_path(), b"{not-json").expect("write corrupt journal");
    assert!(matches!(
        coord.recover_interrupted_revert(0, |_| Ok(())),
        Err(TurnCheckpointError::JournalIo(_))
    ));
    let _ = fs::remove_file(coord.journal_path());

    for e in [
        TurnCheckpointError::InvalidIdentifier("x".into()),
        TurnCheckpointError::DuplicateTurn("t".into()),
        TurnCheckpointError::NonMonotonicHistory {
            last: 2,
            attempted: 1,
        },
        TurnCheckpointError::UnknownTurn("u".into()),
        TurnCheckpointError::ActiveToolCalls(2),
        TurnCheckpointError::OperationInProgress(coord.lock_path()),
        TurnCheckpointError::UnresolvedJournal(coord.journal_path()),
        TurnCheckpointError::JournalOwnershipMismatch("m".into()),
        TurnCheckpointError::from(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "d",
        )),
        TurnCheckpointError::Checkpoint("cp".into()),
        TurnCheckpointError::HistoryTruncationFailed("tr".into()),
    ] {
        assert!(!e.to_string().is_empty());
    }

    // Journal & index validation edge cases (NotFound remove, None ensure_dir, corrupt/mismatched
    // persisted index, cold-start hydration, diverged in-memory entries, max_retained_turns=0).
    let edge_dir = tempfile::tempdir().expect("edge_dir");
    remove_journal_durable(&edge_dir.path().join("missing.json")).expect("missing remove ok");
    ensure_dir_durable(None).expect("none dir ok");

    let bad_idx = edge_dir.path().join("bad-index.json");
    fs::write(&bad_idx, b"{bad").expect("write bad idx");
    assert!(matches!(
        load_existing_index_if_present(&bad_idx, "s1", repo.path()),
        Err(TurnCheckpointError::JournalOwnershipMismatch(_))
    ));

    let zero_repo = tempfile::tempdir().expect("zero_repo");
    init_git_repo(zero_repo.path());
    let zero_journals = tempfile::tempdir().expect("zero_journals");
    let mut c1 = TurnCheckpointCoordinator::new(
        zero_repo.path(),
        zero_journals.path(),
        "sess-edge",
        CheckpointLimits {
            max_retained_turns: 0,
            ..CheckpointLimits::default()
        },
    )
    .expect("c1");
    c1.capture_turn_checkpoint("t1", 1, &[]).expect("t1");
    // Cold-start coordinator hydrates entries from persisted index under lock.
    let mut c2 = TurnCheckpointCoordinator::new(
        zero_repo.path(),
        zero_journals.path(),
        "sess-edge",
        CheckpointLimits::default(),
    )
    .expect("c2");
    c2.capture_turn_checkpoint("t2", 2, &[]).expect("t2");
    // c1 now has stale in-memory entries vs persisted index -> fails closed.
    assert!(matches!(
        c1.capture_turn_checkpoint("t3", 3, &[]),
        Err(TurnCheckpointError::JournalOwnershipMismatch(_))
    ));
    // Wrong session against persisted index fails closed.
    assert!(matches!(
        load_existing_index_if_present(&c2.manifest_path(), "other-sess", zero_repo.path()),
        Err(TurnCheckpointError::JournalOwnershipMismatch(_))
    ));
    // Directory path as index / journal / parent triggers non-NotFound IO errors.
    assert!(matches!(
        load_existing_index_if_present(zero_journals.path(), "sess-edge", zero_repo.path()),
        Err(TurnCheckpointError::JournalIo(_))
    ));
    assert!(remove_journal_durable(zero_journals.path()).is_err());
    let blocker_file = zero_journals.path().join("blocker");
    fs::write(&blocker_file, "x").expect("blocker");
    assert!(ensure_dir_durable(Some(&blocker_file.join("nested"))).is_err());
    assert!(is_guaranteed_pre_mutation_error(
        &CheckpointError::WorkspaceDiverged
    ));
    assert!(!is_guaranteed_pre_mutation_error(&CheckpointError::Io(
        std::io::Error::other("disk")
    )));
    // Pre-mutation drift rejection cleans journal & active_revert without mutating workspace.
    fs::write(zero_repo.path().join("a.txt"), "drift").expect("drift");
    let drift_err = c2
        .revert_to_turn(
            "t2",
            0,
            Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
            Some(&[PathBuf::from("a.txt")]),
            |_| Ok(()),
        )
        .expect_err("empty-tree OID must trigger WorkspaceDiverged");
    assert!(matches!(drift_err, TurnCheckpointError::Checkpoint(_)));
    assert!(!c2.journal_path().exists());
    // validate_journal_against_persisted_index edge branches: missing turn, record mismatch,
    // and lagging-journal crash windows (WorkspaceRestored/Pending and Completed/WorkspaceRestored).
    let mut j = RevertJournal {
        session_id: "sess-edge".into(),
        target_turn_id: "missing-turn".into(),
        target_message_count: 1,
        effective_paths: vec![],
        target_record: c2.entries()[0].record.clone(),
        pre_revert_backup: c2.entries()[1].record.clone(),
        state: RevertJournalState::Pending,
    };
    assert!(validate_journal_against_persisted_index(
        &c2.manifest_path(),
        "sess-edge",
        zero_repo.path(),
        &j,
    )
    .is_err());
    j.target_turn_id = "t1".into();
    j.target_record.commit_oid = "deadbeef".into();
    assert!(validate_journal_against_persisted_index(
        &c2.manifest_path(),
        "sess-edge",
        zero_repo.path(),
        &j,
    )
    .is_err());
    j.target_record = c2.entries()[0].record.clone();
    for (idx_stage, j_stage) in [
        (
            RevertJournalState::WorkspaceRestored,
            RevertJournalState::Pending,
        ),
        (
            RevertJournalState::Completed,
            RevertJournalState::WorkspaceRestored,
        ),
    ] {
        let mut idx =
            load_existing_index_if_present(&c2.manifest_path(), "sess-edge", zero_repo.path())
                .unwrap()
                .unwrap();
        idx.active_revert = Some(PersistedRevertBinding {
            target_turn_id: "t1".into(),
            backup_ref_name: j.pre_revert_backup.ref_name.clone(),
            backup_commit_oid: j.pre_revert_backup.commit_oid.clone(),
            backup_tree_oid: j.pre_revert_backup.tree_oid.clone(),
            effective_paths: vec![],
            stage: idx_stage,
        });
        write_index_atomic(&c2.manifest_path(), &idx).expect("write idx");
        j.state = j_stage;
        let (_, _, eff) = validate_journal_against_persisted_index(
            &c2.manifest_path(),
            "sess-edge",
            zero_repo.path(),
            &j,
        )
        .expect("lagging crash window accepted");
        assert_eq!(eff, idx_stage);
    }
}
