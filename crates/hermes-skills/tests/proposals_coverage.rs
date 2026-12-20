use std::fs;

use hermes_skills::proposals::{ProposalApproval, ProposalError, SkillProposalStore};

const SKILL_V1: &str = "---\nname: cov-skill\ndescription: v1\n---\n# Body v1\n";
const SKILL_V2: &str = "---\nname: cov-skill\ndescription: v2\n---\n# Body v2\n";

#[test]
fn deleted_live_skill_dir_returns_stale_revision_and_file_parent_fails_store_init() {
    let dir = tempfile::tempdir().unwrap();
    let skills = dir.path().join("skills");
    let staging = dir.path().join("staging");
    fs::create_dir_all(skills.join("cov-skill")).unwrap();
    fs::write(skills.join("cov-skill").join("SKILL.md"), SKILL_V1).unwrap();

    let store = SkillProposalStore::new(skills.clone(), staging).unwrap();
    let prop = store
        .stage_proposal("prop-del", "cov-skill", SKILL_V2)
        .unwrap();
    let approval = ProposalApproval {
        proposal_id: prop.proposal_id.clone(),
        target_skill_id: prop.target_skill_id.clone(),
        original_sha256: prop.original_sha256.clone(),
        proposed_sha256: prop.proposed_sha256.clone(),
    };

    // Removing the live skill directory after staging hits the None => None branch -> StaleRevision.
    fs::remove_dir_all(skills.join("cov-skill")).unwrap();
    assert!(matches!(
        store.approve_and_promote(&approval),
        Err(ProposalError::StaleRevision { actual: None, .. })
    ));

    // A regular file as a parent component makes ensure_dir_sync return an I/O error.
    let blocker = dir.path().join("blocker-file");
    fs::write(&blocker, "not-a-dir").unwrap();
    assert!(SkillProposalStore::new(skills, blocker.join("child")).is_err());
}
