use std::fs;

use super::{
    acquire_skill_mutation_lock, approval_consumption_key, ProposalApproval, ProposalError,
    ProposalStatus, SkillProposal, SkillProposalStore, LOCKS_SUBDIR, MAX_PROPOSAL_RECORD_BYTES,
};
use crate::guard::MAX_SINGLE_SKILL_FILE_BYTES;

const VALID_SKILL_V1: &str = "---\nname: demo-skill\ndescription: v1\n---\n# Demo\nStep 1.\n";
const VALID_SKILL_V2: &str =
    "---\nname: demo-skill\ndescription: v2\n---\n# Demo\nStep 1.\nStep 2.\n";

fn approval_for(p: &SkillProposal) -> ProposalApproval {
    ProposalApproval {
        proposal_id: p.proposal_id.clone(),
        target_skill_id: p.target_skill_id.clone(),
        original_sha256: p.original_sha256.clone(),
        proposed_sha256: p.proposed_sha256.clone(),
    }
}

#[test]
fn single_use_approval_cannot_replay_across_separate_staging_roots() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let store_a = SkillProposalStore::new(skills.clone(), base.path().join("staging-a")).unwrap();
    let store_b = SkillProposalStore::new(skills.clone(), base.path().join("staging-b")).unwrap();

    fs::create_dir_all(skills.join("demo-skill")).unwrap();
    fs::write(skills.join("demo-skill").join("SKILL.md"), VALID_SKILL_V1).unwrap();

    let pa = store_a
        .stage_proposal("shared-prop", "demo-skill", VALID_SKILL_V2)
        .unwrap();
    let _pb = store_b
        .stage_proposal("shared-prop", "demo-skill", VALID_SKILL_V2)
        .unwrap();
    let approval = approval_for(&pa);

    // Promote in store_a, then restore the original live revision on disk.
    store_a
        .approve_and_promote(&approval)
        .expect("promote via A");
    fs::write(skills.join("demo-skill").join("SKILL.md"), VALID_SKILL_V1).unwrap();

    // Replaying the same 4-field approval in store_b MUST fail closed via shared consumption registry!
    assert!(matches!(
        store_b.approve_and_promote(&approval),
        Err(ProposalError::NotPending(ProposalStatus::Applied))
    ));
    assert_eq!(
        fs::read_to_string(skills.join("demo-skill").join("SKILL.md")).unwrap(),
        VALID_SKILL_V1
    );

    // Pending proposal whose consumption and applied markers already exist reconciles to Applied.
    let reconciled = store_b
        .recover_interrupted_promotion("shared-prop")
        .expect("reconcile pending with existing marker");
    assert_eq!(reconciled.status, ProposalStatus::Applied);
}

#[test]
fn rejects_categorised_skills_and_covers_integrity_and_list_edges() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");
    let store = SkillProposalStore::new(skills.clone(), staging.clone()).unwrap();

    // Top-level regular files in skills_root do not break staging/promotion.
    fs::write(skills.join("README.md"), "# catalog\n").unwrap();

    // Categorised skill (<skills_root>/<cat>/<skill_id>/SKILL.md) fails closed on stage & approve,
    // including when category == target_skill_id (e.g. skills/same/same/SKILL.md).
    fs::create_dir_all(skills.join("ops").join("cat-skill")).unwrap();
    fs::write(
        skills.join("ops").join("cat-skill").join("SKILL.md"),
        VALID_SKILL_V1,
    )
    .unwrap();
    assert!(matches!(
        store.stage_proposal("p-cat", "cat-skill", VALID_SKILL_V2),
        Err(ProposalError::UnsafeFile(_))
    ));
    fs::create_dir_all(skills.join("same").join("same")).unwrap();
    fs::write(
        skills.join("same").join("same").join("SKILL.md"),
        VALID_SKILL_V1,
    )
    .unwrap();
    assert!(matches!(
        store.stage_proposal("p-same-cat", "same", VALID_SKILL_V2),
        Err(ProposalError::UnsafeFile(_))
    ));

    let p_race = store
        .stage_proposal("p-race-cat", "race-skill", VALID_SKILL_V1)
        .unwrap();
    fs::create_dir_all(skills.join("ops").join("race-skill")).unwrap();
    fs::write(
        skills.join("ops").join("race-skill").join("SKILL.md"),
        VALID_SKILL_V1,
    )
    .unwrap();
    assert!(matches!(
        store.approve_and_promote(&approval_for(&p_race)),
        Err(ProposalError::UnsafeFile(_))
    ));

    // list_pending ignores non-JSON files and ensure_dir_durable(None) succeeds.
    fs::write(staging.join("README.txt"), "ignore").unwrap();
    assert_eq!(store.list_pending().unwrap().len(), 1);
    super::fs_ops::ensure_dir_durable(None).unwrap();

    // Integrity checks: non-canonical target_skill_id, tampered digests, and bad persisted ID in recovery.
    let mut p = store
        .stage_proposal("p-int", "int-skill", VALID_SKILL_V1)
        .unwrap();
    p.target_skill_id = "Int-Skill".into();
    fs::write(staging.join("p-int.json"), serde_json::to_vec(&p).unwrap()).unwrap();
    assert!(matches!(
        store.list_pending(),
        Err(ProposalError::ApprovalMismatch(_))
    ));
    assert!(matches!(
        store.recover_interrupted_promotion("p-int"),
        Err(ProposalError::ApprovalMismatch(_))
    ));

    p.target_skill_id = "int-skill".into();
    p.original_sha256 = Some("0".repeat(64));
    fs::write(staging.join("p-int.json"), serde_json::to_vec(&p).unwrap()).unwrap();
    assert!(matches!(
        store.list_pending(),
        Err(ProposalError::ApprovalMismatch(_))
    ));

    p.original_sha256 = None;
    p.proposed_sha256 = "0".repeat(64);
    fs::write(staging.join("p-int.json"), serde_json::to_vec(&p).unwrap()).unwrap();
    assert!(matches!(
        store.list_pending(),
        Err(ProposalError::ApprovalMismatch(_))
    ));

    p.proposed_content = "x".repeat(MAX_SINGLE_SKILL_FILE_BYTES + 1);
    fs::write(staging.join("p-int.json"), serde_json::to_vec(&p).unwrap()).unwrap();
    assert!(matches!(
        store.list_pending(),
        Err(ProposalError::BudgetExceeded(_))
    ));
    fs::remove_file(staging.join("p-int.json")).unwrap();

    // JSON-escaped control bytes expanding past MAX_STAGED_PROPOSAL_RECORD_BYTES hit staged budget guard.
    let expandable = "\x01".repeat(MAX_SINGLE_SKILL_FILE_BYTES);
    fs::create_dir_all(skills.join("exp-skill")).unwrap();
    fs::write(skills.join("exp-skill").join("SKILL.md"), &expandable).unwrap();
    assert!(matches!(
        store.stage_proposal("p-exp", "exp-skill", &expandable),
        Err(ProposalError::BudgetExceeded(_))
    ));
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_skill_directory_and_named_pipes_without_blocking() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");
    let outside = base.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("SKILL.md"), VALID_SKILL_V1).unwrap();

    let store = SkillProposalStore::new(skills.clone(), staging.clone()).unwrap();
    symlink(&outside, skills.join("linked-skill")).unwrap();
    assert!(matches!(
        store.stage_proposal("p-sym", "linked-skill", VALID_SKILL_V2),
        Err(ProposalError::UnsafeFile(_))
    ));

    // Named pipe (FIFO) substituted for SKILL.md and proposal JSON fails immediately without blocking.
    let fifo_skill_dir = skills.join("fifo-skill");
    fs::create_dir_all(&fifo_skill_dir).unwrap();
    let fifo_skill = fifo_skill_dir.join("SKILL.md");
    let c_fifo_skill = CString::new(fifo_skill.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path passed to mkfifo in tempdir.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    assert_eq!(unsafe { libc::mkfifo(c_fifo_skill.as_ptr(), 0o600) }, 0);
    assert!(matches!(
        store.stage_proposal("p-fifo-skill", "fifo-skill", VALID_SKILL_V1),
        Err(ProposalError::UnsafeFile(_))
    ));

    let fifo_prop = staging.join("fifo-prop.json");
    let c_fifo_prop = CString::new(fifo_prop.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path passed to mkfifo in tempdir.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    assert_eq!(unsafe { libc::mkfifo(c_fifo_prop.as_ptr(), 0o600) }, 0);
    assert!(matches!(
        store.reject_proposal("fifo-prop"),
        Err(ProposalError::UnsafeFile(_))
    ));
}

#[cfg(windows)]
#[test]
fn windows_rejects_junction_skill_directory() {
    use std::process::Command;

    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");
    let outside = base.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("SKILL.md"), VALID_SKILL_V1).unwrap();

    let store = SkillProposalStore::new(skills.clone(), staging).unwrap();
    let junction = skills.join("linked-skill");
    let status = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction.to_string_lossy(),
            &outside.to_string_lossy(),
        ])
        .status()
        .expect("mklink /J");
    assert!(status.success(), "mklink /J failed");

    assert!(matches!(
        store.stage_proposal("p-junc", "linked-skill", VALID_SKILL_V2),
        Err(ProposalError::UnsafeFile(_))
    ));

    // Case-insensitive lookup matches normal Windows filesystem semantics and validate_id.
    fs::create_dir_all(skills.join("MixedSkill")).unwrap();
    fs::write(skills.join("MixedSkill").join("SKILL.md"), VALID_SKILL_V1).unwrap();
    let prop = store
        .stage_proposal("p-ci", "mixedskill", VALID_SKILL_V2)
        .expect("case-insensitive stage");
    assert!(prop.original_sha256.is_some());
}

#[test]
fn list_pending_skips_subdirectories_in_staging_root() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");
    let store = SkillProposalStore::new(skills, staging.clone()).unwrap();
    fs::create_dir_all(staging.join("nested.json")).unwrap();
    assert!(store.list_pending().unwrap().is_empty());
}

#[test]
fn covers_proposal_store_lock_budget_and_promotion_error_branches() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");
    let store = SkillProposalStore::new(skills.clone(), staging.clone()).unwrap();

    // 1. LockBusy propagation on reject_proposal and recover_interrupted_promotion.
    let p_lock = store
        .stage_proposal("p-lock", "lock-target", VALID_SKILL_V1)
        .unwrap();
    {
        let _held = acquire_skill_mutation_lock(&skills, "lock-target").unwrap();
        assert!(matches!(
            store.reject_proposal(&p_lock.proposal_id),
            Err(ProposalError::LockBusy(_))
        ));
        assert!(matches!(
            store.recover_interrupted_promotion(&p_lock.proposal_id),
            Err(ProposalError::LockBusy(_))
        ));
    }

    // 2. claim_consumption_marker covers Indeterminate, Applied, and non-AlreadyExists errors.
    let mut p_rec = store
        .stage_proposal("p-rec", "rec-target", VALID_SKILL_V1)
        .unwrap();
    let lock_rec = acquire_skill_mutation_lock(&skills, "rec-target").unwrap();
    let existing_marker = skills.join(LOCKS_SUBDIR).join("consumed-existing.used");
    fs::write(&existing_marker, "used").unwrap();
    assert!(matches!(
        store.claim_consumption_marker(
            lock_rec.locks_dir(),
            "p-rec",
            &mut p_rec,
            "consumed-existing.used",
            "applied-none.done"
        ),
        Err(ProposalError::NotPending(ProposalStatus::Indeterminate))
    ));
    let applied_file = skills.join(LOCKS_SUBDIR).join("applied-hit.done");
    fs::write(&applied_file, "ok").unwrap();
    assert!(matches!(
        store.claim_consumption_marker(
            lock_rec.locks_dir(),
            "p-rec",
            &mut p_rec,
            "consumed-existing.used",
            "applied-hit.done"
        ),
        Err(ProposalError::NotPending(ProposalStatus::Applied))
    ));
    assert!(matches!(
        store.claim_consumption_marker(
            lock_rec.locks_dir(),
            "p-rec",
            &mut p_rec,
            "missing/bad-marker.used",
            "applied-none.done"
        ),
        Err(ProposalError::Io(_))
    ));
    drop(lock_rec);

    // 3. persist_proposal_update rejects records exceeding MAX_PROPOSAL_RECORD_BYTES.
    let mut oversized = p_rec.clone();
    oversized.unified_diff = "x".repeat(MAX_PROPOSAL_RECORD_BYTES + 64);
    assert!(matches!(
        store.persist_proposal_update("p-rec", &oversized),
        Err(ProposalError::BudgetExceeded(_))
    ));
    // persist_proposal_update propagates write error when proposal target is a directory.
    fs::create_dir_all(staging.join("dir-prop.json")).unwrap();
    assert!(store.persist_proposal_update("dir-prop", &p_lock).is_err());

    // 4. reject_if_categorised_skill_exists propagates UnsafeFile on non-regular SKILL.md.
    fs::create_dir_all(skills.join("cat-a").join("cat-target").join("SKILL.md")).unwrap();
    assert!(matches!(
        store.stage_proposal("p-cat-err", "cat-target", VALID_SKILL_V1),
        Err(ProposalError::UnsafeFile(_))
    ));

    // 5. Pre-existing applied-<key>.done without consumed-<key>.used fails applied marker write.
    let p_app = store
        .stage_proposal("p-app-dup", "app-dup-target", VALID_SKILL_V1)
        .unwrap();
    let key = approval_consumption_key(
        &p_app.proposal_id,
        &p_app.target_skill_id,
        p_app.original_sha256.as_deref(),
        &p_app.proposed_sha256,
    );
    fs::create_dir_all(skills.join(LOCKS_SUBDIR)).unwrap();
    fs::write(
        skills
            .join(LOCKS_SUBDIR)
            .join(format!("applied-{key}.done")),
        "preexisting",
    )
    .unwrap();
    let approval = ProposalApproval {
        proposal_id: p_app.proposal_id.clone(),
        target_skill_id: p_app.target_skill_id.clone(),
        original_sha256: p_app.original_sha256.clone(),
        proposed_sha256: p_app.proposed_sha256.clone(),
    };
    assert!(matches!(
        store.approve_and_promote(&approval),
        Err(ProposalError::AlreadyExists(_))
    ));

    // 6. Promotion write_atomic_replace_contained_at failure and marker non-AlreadyExists error.
    // SAFETY: geteuid has no safety preconditions.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        use std::os::unix::fs::PermissionsExt;
        // Read-only target skill dir fails SKILL.md atomic replace during approve_and_promote.
        let ro_skill = skills.join("ro-skill");
        fs::create_dir_all(&ro_skill).unwrap();
        fs::write(ro_skill.join("SKILL.md"), VALID_SKILL_V1).unwrap();
        let p_ro = store
            .stage_proposal("p-ro-skill", "ro-skill", VALID_SKILL_V2)
            .unwrap();
        fs::set_permissions(&ro_skill, fs::Permissions::from_mode(0o500)).unwrap();
        let appr_ro = ProposalApproval {
            proposal_id: p_ro.proposal_id.clone(),
            target_skill_id: p_ro.target_skill_id.clone(),
            original_sha256: p_ro.original_sha256.clone(),
            proposed_sha256: p_ro.proposed_sha256.clone(),
        };
        assert!(matches!(
            store.approve_and_promote(&appr_ro),
            Err(ProposalError::Io(_))
        ));
        fs::set_permissions(&ro_skill, fs::Permissions::from_mode(0o700)).unwrap();

        // Read-only .skill-locks dir (with existing lock file) fails marker write with EACCES.
        let p_merr = store
            .stage_proposal("p-merr", "merr-skill", VALID_SKILL_V1)
            .unwrap();
        let locks_dir = skills.join(LOCKS_SUBDIR);
        fs::write(locks_dir.join("merr-skill.lock"), "").unwrap();
        fs::set_permissions(&locks_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let appr_merr = ProposalApproval {
            proposal_id: p_merr.proposal_id.clone(),
            target_skill_id: p_merr.target_skill_id.clone(),
            original_sha256: p_merr.original_sha256.clone(),
            proposed_sha256: p_merr.proposed_sha256.clone(),
        };
        assert!(matches!(
            store.approve_and_promote(&appr_merr),
            Err(ProposalError::Io(_))
        ));
        fs::set_permissions(&locks_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let win_skill = skills.join("win-locked-skill");
        fs::create_dir_all(&win_skill).unwrap();
        let skill_md = win_skill.join("SKILL.md");
        fs::write(&skill_md, VALID_SKILL_V1).unwrap();
        let p_wl = store
            .stage_proposal("p-win-lock", "win-locked-skill", VALID_SKILL_V2)
            .unwrap();
        let _holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x0000_0001)
            .open(&skill_md)
            .unwrap();
        assert!(matches!(
            store.approve_and_promote(&approval_for(&p_wl)),
            Err(ProposalError::Io(_))
        ));
    }
}
