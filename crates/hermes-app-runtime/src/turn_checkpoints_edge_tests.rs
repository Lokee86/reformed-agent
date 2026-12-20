use std::fs;
use std::path::PathBuf;
use std::process::Command;

use hermes_tools::git_checkpoint::CheckpointLimits;

use super::journal::map_try_lock_error;
#[cfg(unix)]
use super::tests::bind_pending_journal_for_test;
use super::tests::init_git_repo;
#[cfg(unix)]
use super::{RevertJournal, RevertJournalState};
use super::{TurnCheckpointCoordinator, TurnCheckpointError};

#[test]
fn covers_coordinator_error_propagation_and_rollback_edge_paths() {
    // 1. TryLockError::Error maps to JournalIo.
    assert!(matches!(
        map_try_lock_error(
            std::fs::TryLockError::Error(std::io::Error::other("lock io")),
            PathBuf::from("x.lock"),
        ),
        TurnCheckpointError::JournalIo(_)
    ));

    // 2. Corrupt persisted manifest propagates on sync_entries_under_lock.
    let repo = tempfile::tempdir().expect("repo");
    init_git_repo(repo.path());
    let journals = tempfile::tempdir().expect("journals");
    let mut coord = TurnCheckpointCoordinator::new(
        repo.path(),
        journals.path(),
        "sess-err",
        CheckpointLimits::default(),
    )
    .expect("coord");
    fs::write(coord.manifest_path(), b"{corrupt").expect("corrupt manifest");
    assert!(coord
        .capture_turn_checkpoint("t1", 1, &[PathBuf::from("notes.txt")])
        .is_err());
    fs::remove_file(coord.manifest_path()).expect("remove corrupt manifest");

    // 3. diff_turns and compute_revert_paths propagate errors when a ref is deleted.
    fs::write(repo.path().join("notes.txt"), "e1\n").expect("e1");
    let t1 = coord
        .capture_turn_checkpoint("turn-1", 1, &[PathBuf::from("notes.txt")])
        .expect("t1")
        .clone();
    fs::write(repo.path().join("notes.txt"), "e2\n").expect("e2");
    let _t2 = coord
        .capture_turn_checkpoint("turn-2", 2, &[PathBuf::from("notes.txt")])
        .expect("t2")
        .clone();
    let del = Command::new("git")
        .args(["update-ref", "-d", &t1.record.ref_name])
        .current_dir(repo.path())
        .status()
        .expect("delete ref");
    assert!(del.success());
    assert!(coord.diff_turns("turn-1", "turn-2").is_err());
    assert!(coord
        .revert_to_turn("turn-1", 0, None, None, |_| Ok(()))
        .is_err());

    // 4. Non-pre-mutation restore error (directory replacing target file during pre_restore_hook)
    //    leaves the Pending journal intact rather than aborting it.
    let repo_hook = tempfile::tempdir().expect("repo_hook");
    init_git_repo(repo_hook.path());
    let j_hook = tempfile::tempdir().expect("j_hook");
    let mut ch = TurnCheckpointCoordinator::new(
        repo_hook.path(),
        j_hook.path(),
        "sess-hook",
        CheckpointLimits::default(),
    )
    .expect("ch");
    fs::write(repo_hook.path().join("notes.txt"), "h1\n").expect("h1");
    ch.capture_turn_checkpoint("turn-1", 1, &[PathBuf::from("notes.txt")])
        .expect("h1 cap");
    fs::write(repo_hook.path().join("notes.txt"), "h2\n").expect("h2");
    ch.capture_turn_checkpoint("turn-2", 2, &[PathBuf::from("notes.txt")])
        .expect("h2 cap");
    let target_note = repo_hook.path().join("notes.txt");
    let err = ch
        .revert_to_turn_with_pre_restore_hook(
            "turn-1",
            0,
            None,
            None,
            |_| Ok(()),
            || {
                let _ = fs::remove_file(&target_note);
                let _ = fs::create_dir(&target_note);
            },
        )
        .unwrap_err();
    assert!(matches!(err, TurnCheckpointError::Checkpoint(_)));
    assert!(ch.journal_path().exists());

    // 5. Missing .git directory propagates errors on list_persisted_refs and revert backup capture.
    let repo_nogit = tempfile::tempdir().expect("repo_nogit");
    init_git_repo(repo_nogit.path());
    let j_nogit = tempfile::tempdir().expect("j_nogit");
    let mut cng = TurnCheckpointCoordinator::new(
        repo_nogit.path(),
        j_nogit.path(),
        "sess-ng",
        CheckpointLimits::default(),
    )
    .expect("cng");
    fs::write(repo_nogit.path().join("notes.txt"), "ng1\n").expect("ng1");
    cng.capture_turn_checkpoint("turn-1", 1, &[PathBuf::from("notes.txt")])
        .expect("ng1 cap");
    fs::remove_dir_all(repo_nogit.path().join(".git")).expect("remove .git");
    assert!(cng.list_persisted_refs().is_err());
    assert!(cng
        .revert_to_turn("turn-1", 0, None, None, |_| Ok(()))
        .is_err());

    // 6. Read-only journals dir triggers persist_index rollback in capture_turn_checkpoint and
    //    finish_terminal_recovery errors in Pending and WorkspaceRestored recovery.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let repo_ro = tempfile::tempdir().expect("repo_ro");
        init_git_repo(repo_ro.path());
        let j_ro = tempfile::tempdir().expect("j_ro");
        let mut cro = TurnCheckpointCoordinator::new(
            repo_ro.path(),
            j_ro.path(),
            "sess-ro",
            CheckpointLimits::default(),
        )
        .expect("cro");
        fs::write(repo_ro.path().join("notes.txt"), "r1\n").expect("r1");
        let rt1 = cro
            .capture_turn_checkpoint("turn-1", 1, &[PathBuf::from("notes.txt")])
            .expect("rt1")
            .clone();
        fs::write(repo_ro.path().join("notes.txt"), "r2\n").expect("r2");
        let rt2 = cro
            .capture_turn_checkpoint("turn-2", 2, &[PathBuf::from("notes.txt")])
            .expect("rt2")
            .clone();

        // Capture rolls back in-memory entries when persist_index fails.
        fs::set_permissions(j_ro.path(), fs::Permissions::from_mode(0o500)).expect("ro j");
        let prev_len = cro.entries().len();
        assert!(cro
            .capture_turn_checkpoint("turn-3", 3, &[PathBuf::from("notes.txt")])
            .is_err());
        assert_eq!(cro.entries().len(), prev_len);
        fs::set_permissions(j_ro.path(), fs::Permissions::from_mode(0o700)).expect("rw j");

        // Pending recovery propagates finish_terminal_recovery error.
        let pend_j = RevertJournal {
            session_id: "sess-ro".into(),
            target_turn_id: "turn-1".into(),
            target_message_count: 1,
            effective_paths: vec![PathBuf::from("notes.txt")],
            target_record: rt1.record.clone(),
            pre_revert_backup: rt2.record.clone(),
            state: RevertJournalState::Pending,
        };
        bind_pending_journal_for_test(&cro, &pend_j);
        fs::set_permissions(j_ro.path(), fs::Permissions::from_mode(0o500)).expect("ro j");
        assert!(cro.recover_interrupted_revert(0, |_| Ok(())).is_err());
        fs::set_permissions(j_ro.path(), fs::Permissions::from_mode(0o700)).expect("rw j");

        // WorkspaceRestored recovery propagates finish_terminal_recovery error.
        let wr_j = RevertJournal {
            state: RevertJournalState::WorkspaceRestored,
            ..pend_j
        };
        bind_pending_journal_for_test(&cro, &wr_j);
        fs::set_permissions(j_ro.path(), fs::Permissions::from_mode(0o500)).expect("ro j");
        assert!(cro.recover_interrupted_revert(0, |_| Ok(())).is_err());
        fs::set_permissions(j_ro.path(), fs::Permissions::from_mode(0o700)).expect("rw j");
    }
}

#[test]
fn failed_index_persist_at_retention_limit_does_not_prune_oldest_ref() {
    let repo = tempfile::tempdir().expect("repo");
    init_git_repo(repo.path());
    let journals = tempfile::tempdir().expect("journals");
    let limits = CheckpointLimits {
        max_retained_turns: 2,
        ..CheckpointLimits::default()
    };
    let mut coord =
        TurnCheckpointCoordinator::new(repo.path(), journals.path(), "sess-retain", limits)
            .expect("coord");

    fs::write(repo.path().join("notes.txt"), "v1\n").expect("v1");
    let t1 = coord
        .capture_turn_checkpoint("turn-1", 1, &[PathBuf::from("notes.txt")])
        .expect("t1")
        .clone();
    fs::write(repo.path().join("notes.txt"), "v2\n").expect("v2");
    let t2 = coord
        .capture_turn_checkpoint("turn-2", 2, &[PathBuf::from("notes.txt")])
        .expect("t2")
        .clone();

    // Inject an index persistence failure when capturing at the retention limit.
    coord.fail_next_index_persist();
    fs::write(repo.path().join("notes.txt"), "v3\n").expect("v3");
    let err = coord
        .capture_turn_checkpoint("turn-3", 3, &[PathBuf::from("notes.txt")])
        .expect_err("injected index write failure must fail capture");
    assert!(matches!(err, TurnCheckpointError::JournalIo(_)));

    // Previous index and oldest Git ref must remain intact so turn-1 is still restorable.
    let ids: Vec<&str> = coord.entries().iter().map(|e| e.turn_id.as_str()).collect();
    assert_eq!(ids, vec!["turn-1", "turn-2"]);
    let refs_after_fail = coord.list_persisted_refs().expect("refs after fail");
    assert!(
        refs_after_fail.contains(&t1.record.ref_name),
        "turn-1 ref was pruned before index persisted: {refs_after_fail:?}"
    );
    assert!(refs_after_fail.contains(&t2.record.ref_name));

    // Once index persistence succeeds on retry, pruning removes turn-1's ref.
    let t3 = coord
        .capture_turn_checkpoint("turn-3", 3, &[PathBuf::from("notes.txt")])
        .expect("t3 retry")
        .clone();
    let ids_after: Vec<&str> = coord.entries().iter().map(|e| e.turn_id.as_str()).collect();
    assert_eq!(ids_after, vec!["turn-2", "turn-3"]);
    let refs_after_ok = coord.list_persisted_refs().expect("refs after ok");
    assert!(!refs_after_ok.contains(&t1.record.ref_name));
    assert!(refs_after_ok.contains(&t2.record.ref_name));
    assert!(refs_after_ok.contains(&t3.record.ref_name));
}
