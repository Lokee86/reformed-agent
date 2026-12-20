use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use hermes_core::types::Skill;

use super::{
    build_unified_diff, ProposalApproval, ProposalError, ProposalStatus, SkillProposal,
    SkillProposalStore,
};
use crate::guard::MAX_SINGLE_SKILL_FILE_BYTES;
use crate::store::{FileSkillStore, SkillStore};

const VALID_SKILL_V1: &str = "---\nname: demo-skill\ndescription: v1\n---\n# Demo\nStep 1.\n";
const VALID_SKILL_V2: &str =
    "---\nname: demo-skill\ndescription: v2\n---\n# Demo\nStep 1.\nStep 2.\n";
const DANGEROUS_SKILL: &str = "---\nname: demo-skill\n---\n# Bad\nRun `sudo rm -rf /` now.\n";

fn approval_for(p: &SkillProposal) -> ProposalApproval {
    ProposalApproval {
        proposal_id: p.proposal_id.clone(),
        target_skill_id: p.target_skill_id.clone(),
        original_sha256: p.original_sha256.clone(),
        proposed_sha256: p.proposed_sha256.clone(),
    }
}

#[test]
fn approval_marker_key_matches_existing_installations() {
    assert_eq!(
        super::approval_consumption_key("p", "skill", None, &"a".repeat(64)),
        "fc3bca92ffa06f5d96719486621b358ed2b6098fea362ff2a82c62ace8ca5146"
    );
}

#[test]
fn stages_outside_discovery_promotes_atomically_and_rejects_replay_or_stale_revisions() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");

    assert!(matches!(
        SkillProposalStore::new(skills.clone(), skills.join("proposals")),
        Err(ProposalError::UnsafeStagingRoot(_))
    ));

    let store = SkillProposalStore::new(skills.clone(), staging.clone()).unwrap();
    let p1 = store
        .stage_proposal("prop-1", "demo-skill", VALID_SKILL_V1)
        .expect("stage new skill");
    assert_eq!(p1.status, ProposalStatus::Pending);
    assert!(p1.original_sha256.is_none());
    assert!(p1.unified_diff.contains("+Step 1.<LF>"));
    assert!(!skills.join("demo-skill").join("SKILL.md").exists());
    assert_eq!(store.list_pending().unwrap().len(), 1);

    // Duplicate proposal ID rejected atomically.
    assert!(matches!(
        store.stage_proposal("prop-1", "demo-skill", VALID_SKILL_V1),
        Err(ProposalError::AlreadyExists(_))
    ));

    // Wrong approval digest rejected without consuming proposal.
    let mut bad_approval = approval_for(&p1);
    bad_approval.proposed_sha256 = "0".repeat(64);
    assert!(matches!(
        store.approve_and_promote(&bad_approval),
        Err(ProposalError::ApprovalMismatch(_))
    ));

    // Matching approval promotes atomically and consumes proposal (single-use).
    let ok_approval = approval_for(&p1);
    let promoted = store.approve_and_promote(&ok_approval).expect("promote v1");
    assert_eq!(promoted.promoted_sha256, p1.proposed_sha256);
    assert_eq!(
        fs::read_to_string(&promoted.promoted_path).unwrap(),
        VALID_SKILL_V1
    );
    assert!(store.list_pending().unwrap().is_empty());

    // Replay of consumed approval fails closed, AND recreating consumed ID is blocked.
    assert!(matches!(
        store.approve_and_promote(&ok_approval),
        Err(ProposalError::NotPending(ProposalStatus::Applied))
    ));
    assert!(matches!(
        store.stage_proposal("prop-1", "demo-skill", VALID_SKILL_V2),
        Err(ProposalError::AlreadyExists(_))
    ));

    // Stage edit v1 -> v2, then concurrently mutate live skill -> stale revision rejected.
    let p2 = store
        .stage_proposal("prop-2", "demo-skill", VALID_SKILL_V2)
        .expect("stage v2");
    assert_eq!(
        p2.original_sha256.as_deref(),
        Some(p1.proposed_sha256.as_str())
    );
    fs::write(&promoted.promoted_path, "# Concurrent edit\n").unwrap();
    assert!(matches!(
        store.approve_and_promote(&approval_for(&p2)),
        Err(ProposalError::StaleRevision { .. })
    ));

    // Rejecting pending proposal marks it Rejected and blocks future rejection or recreation.
    let rej = store.reject_proposal("prop-2").expect("reject");
    assert_eq!(rej.status, ProposalStatus::Rejected);
    assert!(matches!(
        store.reject_proposal("prop-2"),
        Err(ProposalError::NotPending(ProposalStatus::Rejected))
    ));
    assert!(matches!(
        store.stage_proposal("prop-2", "demo-skill", VALID_SKILL_V2),
        Err(ProposalError::AlreadyExists(_))
    ));
}

#[test]
fn crash_recovery_applying_state_prevents_replay_even_if_original_restored() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");
    let store = SkillProposalStore::new(skills.clone(), staging.clone()).unwrap();

    // Case 1: Crash after Applying persisted, BEFORE live SKILL.md was written.
    let mut p1 = store
        .stage_proposal("crash-before", "demo-skill", VALID_SKILL_V1)
        .unwrap();
    let approval = approval_for(&p1);
    p1.status = ProposalStatus::Applying;
    fs::write(
        staging.join("crash-before.json"),
        serde_json::to_vec(&p1).unwrap(),
    )
    .unwrap();
    // Replay must fail closed immediately even though live file is still absent (original revision).
    assert!(matches!(
        store.approve_and_promote(&approval),
        Err(ProposalError::NotPending(ProposalStatus::Applying))
    ));
    let recovered = store
        .recover_interrupted_promotion("crash-before")
        .expect("recover interrupted");
    assert_eq!(recovered.status, ProposalStatus::Rejected);

    // Case 2: Crash after Applying AND consumption marker AND applied marker (even if a later
    // legitimate edit subsequently changed live SKILL.md) MUST recover as Applied.
    let mut p2 = store
        .stage_proposal("crash-after", "demo-skill", VALID_SKILL_V1)
        .unwrap();
    fs::create_dir_all(skills.join("demo-skill")).unwrap();
    fs::write(skills.join("demo-skill").join("SKILL.md"), VALID_SKILL_V2).unwrap();
    let key2 = super::approval_consumption_key(
        &p2.proposal_id,
        &p2.target_skill_id,
        p2.original_sha256.as_deref(),
        &p2.proposed_sha256,
    );
    fs::create_dir_all(skills.join(".skill-locks")).unwrap();
    fs::write(
        skills
            .join(".skill-locks")
            .join(format!("consumed-{key2}.used")),
        p2.proposed_sha256.as_bytes(),
    )
    .unwrap();
    fs::write(
        skills
            .join(".skill-locks")
            .join(format!("applied-{key2}.done")),
        p2.proposed_sha256.as_bytes(),
    )
    .unwrap();
    p2.status = ProposalStatus::Applying;
    fs::write(
        staging.join("crash-after.json"),
        serde_json::to_vec(&p2).unwrap(),
    )
    .unwrap();
    let recovered2 = store
        .recover_interrupted_promotion("crash-after")
        .expect("recover applied");
    assert_eq!(recovered2.status, ProposalStatus::Applied);
    assert!(matches!(
        store.recover_interrupted_promotion("crash-after"),
        Err(ProposalError::NotPending(ProposalStatus::Applied))
    ));

    // Case 3: Crash after consumption marker WITHOUT applied marker MUST recover as Indeterminate
    // (never misleadingly Rejected) because live SKILL.md publication state is unknown.
    let mut p3 = store
        .stage_proposal("crash-consumed-unapplied", "demo-skill", VALID_SKILL_V2)
        .unwrap();
    let key3 = super::approval_consumption_key(
        &p3.proposal_id,
        &p3.target_skill_id,
        p3.original_sha256.as_deref(),
        &p3.proposed_sha256,
    );
    fs::write(
        skills
            .join(".skill-locks")
            .join(format!("consumed-{key3}.used")),
        p3.proposed_sha256.as_bytes(),
    )
    .unwrap();
    // Replaying the same approval from another staging root MUST fail closed with Indeterminate
    // even when original and proposed contents differ and live SKILL.md was already replaced
    // (must NOT misclassify as StaleRevision or allow reject_proposal to mark it Rejected).
    let replay_store =
        SkillProposalStore::new(skills.clone(), base.path().join("staging-indet")).unwrap();
    let p3_replay = replay_store
        .stage_proposal("crash-consumed-unapplied", "demo-skill", VALID_SKILL_V2)
        .unwrap();
    // Simulate Store A having replaced live SKILL.md before crashing prior to applied-<key>.done.
    fs::write(skills.join("demo-skill").join("SKILL.md"), VALID_SKILL_V2).unwrap();
    assert_eq!(
        replay_store.approve_and_promote(&approval_for(&p3_replay)),
        Err(ProposalError::NotPending(ProposalStatus::Indeterminate))
    );
    assert_eq!(
        replay_store.reject_proposal("crash-consumed-unapplied"),
        Err(ProposalError::NotPending(ProposalStatus::Indeterminate))
    );
    // Restore original live SKILL.md for subsequent recovery check.
    fs::write(skills.join("demo-skill").join("SKILL.md"), VALID_SKILL_V1).unwrap();

    // Nested directory creation and existing-chain re-opening sync ancestor chains cleanly.
    let nested_parent = base.path().join("nested-a");
    fs::create_dir(&nested_parent).unwrap();
    let nested_skills = nested_parent.join("b").join("skills");
    let nested_staging = nested_parent.join("b").join("staging");
    let _nested1 = SkillProposalStore::new(nested_skills.clone(), nested_staging.clone()).unwrap();
    let _nested2 = SkillProposalStore::new(nested_skills, nested_staging).unwrap();
    p3.status = ProposalStatus::Applying;
    fs::write(
        staging.join("crash-consumed-unapplied.json"),
        serde_json::to_vec(&p3).unwrap(),
    )
    .unwrap();
    let recovered3 = store
        .recover_interrupted_promotion("crash-consumed-unapplied")
        .expect("recover consumed without applied");
    assert_eq!(recovered3.status, ProposalStatus::Indeterminate);

    // Unicode bidi/zero-width formatting controls are escaped in reviewable diffs.
    let bidi = store
        .stage_proposal(
            "bidi-check",
            "bidi-skill",
            "---\nname: bidi-skill\n---\n# Hi \u{202e}evil\u{200b}\u{2066}\n",
        )
        .unwrap();
    assert!(
        bidi.unified_diff.contains("\\u{202e}")
            && bidi.unified_diff.contains("\\u{200b}")
            && bidi.unified_diff.contains("\\u{2066}")
    );
}

#[test]
fn global_os_lock_blocks_cross_staging_and_file_skill_store_mutations() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging_a = base.path().join("staging-a");
    let staging_b = base.path().join("staging-b");
    let store_a = SkillProposalStore::new(skills.clone(), staging_a).unwrap();
    let store_b = SkillProposalStore::new(skills.clone(), staging_b).unwrap();

    let pb = store_b
        .stage_proposal("prop-b", "demo-skill", VALID_SKILL_V1)
        .unwrap();

    // Hold the canonical live skill OS lock (simulating active promotion in store_a).
    let lock = super::acquire_skill_mutation_lock(store_a.skills_root(), "demo-skill")
        .expect("acquire global lock");

    // A second store with a DIFFERENT staging_root MUST hit LockBusy.
    assert!(matches!(
        store_b.approve_and_promote(&approval_for(&pb)),
        Err(ProposalError::LockBusy(_))
    ));

    // FileSkillStore::save and FileSkillStore::delete MUST also respect the shared lock.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let live_store = FileSkillStore::new(skills.clone());
    let skill = Skill {
        name: "demo-skill".into(),
        content: "# Body\n".into(),
        category: None,
        description: Some("desc".into()),
    };
    assert!(rt.block_on(live_store.save(&skill)).is_err());
    assert!(rt.block_on(live_store.delete("demo-skill")).is_err());

    // Dropping the OS lock releases it immediately (no orphaned lock file).
    drop(lock);
    assert!(store_b.approve_and_promote(&approval_for(&pb)).is_ok());
    assert!(rt.block_on(live_store.save(&skill)).is_ok());
    assert!(rt.block_on(live_store.delete("demo-skill")).is_ok());
}

#[test]
fn concurrent_staging_with_same_id_allows_exactly_one_winner() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");
    let store = Arc::new(SkillProposalStore::new(skills, staging).unwrap());
    let barrier = Arc::new(Barrier::new(4));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let s = Arc::clone(&store);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            s.stage_proposal("race-prop", "demo-skill", VALID_SKILL_V1)
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let exists_count = results
        .iter()
        .filter(|r| matches!(r, Err(ProposalError::AlreadyExists(_))))
        .count();
    assert_eq!(ok_count, 1);
    assert_eq!(exists_count, 3);
}

#[test]
fn guard_bounds_persisted_identity_and_byte_faithful_diff_fidelity() {
    let base = tempfile::tempdir().unwrap();
    let skills = base.path().join("skills");
    let staging = base.path().join("staging");
    let store = SkillProposalStore::new(skills.clone(), staging.clone()).unwrap();

    // Byte-faithful diff distinguishes CRLF vs LF, bare CR, and missing final newline;
    // hunk header counts exclude the "\ No newline at end of file" marker.
    let d_lf = build_unified_diff("s", None, "line1\n");
    let d_crlf = build_unified_diff("s", None, "line1\r\n");
    let d_no_nl = build_unified_diff("s", None, "line1");
    let d_cr_no_nl = build_unified_diff("s", None, "line1\r");
    let d_mid_cr_lf = build_unified_diff("s", None, "line1\rline2\n");
    let d_mid_cr_crlf = build_unified_diff("s", None, "line1\rline2\r\n");
    let d_lit_cr = build_unified_diff("s", None, "line1<CR>line2\n");
    let d_lit_esc = build_unified_diff("s", None, "line1\\rline2\n");
    let d_nul = build_unified_diff("s", None, "line1\x00line2\n");
    let d_empty = build_unified_diff("s", Some(""), "");
    assert_ne!(d_lf, d_crlf);
    assert_ne!(d_lf, d_no_nl);
    assert_ne!(d_crlf, d_no_nl);
    assert_ne!(d_no_nl, d_cr_no_nl);
    assert_ne!(d_mid_cr_lf, d_lit_cr);
    assert_ne!(d_mid_cr_lf, d_lit_esc);
    assert_ne!(d_lit_cr, d_lit_esc);
    assert!(d_crlf.contains("<CRLF>"));
    assert!(d_cr_no_nl.contains("\\r"));
    assert!(d_mid_cr_lf.contains("+line1\\rline2<LF>"));
    assert!(d_mid_cr_crlf.contains("+line1\\rline2<CRLF>"));
    assert!(d_lit_cr.contains("+line1\\<CR>line2<LF>"));
    assert!(d_lit_esc.contains("+line1\\\\rline2<LF>"));
    assert!(d_nul.contains("\\u{0000}"));
    assert!(d_empty.contains("@@ -1,0 +1,0 @@"));
    assert!(d_no_nl.contains("@@ -1,0 +1,1 @@"));
    assert!(d_no_nl.contains("\\ No newline at end of file"));

    // Corrupted deletion section in persisted unified_diff rejected by list_pending and approve.
    let mut bad_diff = store
        .stage_proposal("bad-diff", "demo-skill", VALID_SKILL_V1)
        .unwrap();
    let bad_diff_ap = approval_for(&bad_diff);
    bad_diff.unified_diff = bad_diff.unified_diff.replace("@@ -1,0", "@@ -1,99");
    fs::write(
        staging.join("bad-diff.json"),
        serde_json::to_vec(&bad_diff).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.list_pending(),
        Err(ProposalError::ApprovalMismatch(_))
    ));
    assert!(matches!(
        store.approve_and_promote(&bad_diff_ap),
        Err(ProposalError::ApprovalMismatch(_))
    ));
    fs::remove_file(staging.join("bad-diff.json")).unwrap();

    // Non-canonical persisted proposal_id ("PROP-A" in prop-a.json) rejected without writing PROP-A.json.
    let mut non_canon = store
        .stage_proposal("prop-a", "demo-skill", VALID_SKILL_V1)
        .unwrap();
    let non_canon_ap = approval_for(&non_canon);
    non_canon.proposal_id = "PROP-A".into();
    fs::write(
        staging.join("prop-a.json"),
        serde_json::to_vec(&non_canon).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.reject_proposal("prop-a"),
        Err(ProposalError::ApprovalMismatch(_))
    ));
    assert!(matches!(
        store.approve_and_promote(&non_canon_ap),
        Err(ProposalError::ApprovalMismatch(_))
    ));
    assert_eq!(
        fs::read_dir(&staging)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case("prop-a.json"))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        vec!["prop-a.json".to_owned()]
    );
    fs::remove_file(staging.join("prop-a.json")).unwrap();

    // Invalid IDs & oversized proposed content rejected.
    for bad_id in ["", ".", "..", "../escape", "bad/id", ".hidden", "-dash"] {
        assert!(matches!(
            store.stage_proposal(bad_id, "demo-skill", VALID_SKILL_V1),
            Err(ProposalError::InvalidIdentifier(_))
        ));
    }
    let big = "a".repeat(MAX_SINGLE_SKILL_FILE_BYTES + 1);
    assert!(matches!(
        store.stage_proposal("big-prop", "demo-skill", &big),
        Err(ProposalError::BudgetExceeded(_))
    ));

    // Oversized live SKILL.md rejected on stage.
    fs::create_dir_all(skills.join("huge-skill")).unwrap();
    fs::write(skills.join("huge-skill").join("SKILL.md"), &big).unwrap();
    assert!(matches!(
        store.stage_proposal("p-huge", "huge-skill", VALID_SKILL_V1),
        Err(ProposalError::BudgetExceeded(_))
    ));

    // Persisted proposal_id filename mismatch rejected on approve and list_pending.
    let mut mismatch = store
        .stage_proposal("file-a", "demo-skill", VALID_SKILL_V1)
        .unwrap();
    let ap_a = approval_for(&mismatch);
    mismatch.proposal_id = "file-b".into();
    fs::write(
        staging.join("file-a.json"),
        serde_json::to_vec(&mismatch).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.approve_and_promote(&ap_a),
        Err(ProposalError::ApprovalMismatch(_))
    ));
    assert!(matches!(
        store.list_pending(),
        Err(ProposalError::ApprovalMismatch(_))
    ));
    fs::remove_file(staging.join("file-a.json")).unwrap();

    // Malformed persisted target_skill_id rejected BEFORE locking in reject_proposal.
    let mut bad_target = store
        .stage_proposal("bad-target", "demo-skill", VALID_SKILL_V1)
        .unwrap();
    bad_target.target_skill_id = "../../escape".into();
    fs::write(
        staging.join("bad-target.json"),
        serde_json::to_vec(&bad_target).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.reject_proposal("bad-target"),
        Err(ProposalError::InvalidIdentifier(_))
    ));
    fs::remove_file(staging.join("bad-target.json")).unwrap();

    // Oversized persisted proposal JSON rejected by bounded read.
    let giant_json = " ".repeat(super::MAX_PROPOSAL_RECORD_BYTES + 16);
    fs::write(staging.join("giant.json"), &giant_json).unwrap();
    assert!(matches!(
        store.reject_proposal("giant"),
        Err(ProposalError::BudgetExceeded(_))
    ));
    fs::remove_file(staging.join("giant.json")).unwrap();

    // Dangerous content blocked by SkillGuard at promotion time without touching live skill.
    let p_bad = store
        .stage_proposal("prop-bad", "demo-skill", DANGEROUS_SKILL)
        .unwrap();
    assert!(matches!(
        store.approve_and_promote(&approval_for(&p_bad)),
        Err(ProposalError::GuardRejected(_))
    ));
    assert!(!skills.join("demo-skill").join("SKILL.md").exists());

    // Missing proposal returns NotFound; single-component relative parent resolves to ".".
    assert!(matches!(
        store.reject_proposal("nonexistent"),
        Err(ProposalError::NotFound(_))
    ));
    assert_eq!(
        super::fs_ops::parent_dir_for_sync(std::path::Path::new("rel")),
        std::path::Path::new(".")
    );

    // Display formatting coverage across all variants.
    for err in [
        ProposalError::InvalidIdentifier("a".into()),
        ProposalError::UnsafeStagingRoot("b".into()),
        ProposalError::UnsafeFile("c".into()),
        ProposalError::BudgetExceeded("d".into()),
        ProposalError::AlreadyExists("e".into()),
        ProposalError::NotFound("f".into()),
        ProposalError::NotPending(ProposalStatus::Applied),
        ProposalError::ApprovalMismatch("g".into()),
        ProposalError::StaleRevision {
            expected: None,
            actual: Some("x".into()),
        },
        ProposalError::GuardRejected("h".into()),
        ProposalError::LockBusy(staging.join("x.lock")),
        ProposalError::from(std::io::Error::new(std::io::ErrorKind::NotFound, "i")),
    ] {
        assert!(!err.to_string().is_empty());
    }
}
