//! Tests for local-native `skills.proposals.*` RPC authorization, pagination, diff caps and
//! revision-bound approve/reject.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use hermes_skills::{compute_proposal_revision_sha256, SkillProposalStore};
use serde_json::json;

use crate::chat::{Chat, Conn, Origin};
use crate::rpc_authorize::RpcAuthGate;

const SAFE_SKILL: &str =
    "---\nname: rpc-demo\ndescription: Safe skill\n---\n\n# Demo\n\nSafe body.\n";

fn test_chat(home: &std::path::Path) -> Arc<Chat> {
    let cfg = hermes_config::load_config(home.to_str()).unwrap();
    Arc::new(Chat::new(cfg))
}

fn local_native_conn() -> Conn {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut conn = Conn::with_gate(
        1,
        tx,
        false,
        RpcAuthGate::for_gateway_connection(true, Arc::new(AtomicU64::new(1))),
    );
    conn.origin = Origin::Local;
    conn.host_input = true;
    conn
}

fn webapp_conn() -> Conn {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut conn = Conn::with_gate(
        2,
        tx,
        false,
        RpcAuthGate::for_gateway_connection(false, Arc::new(AtomicU64::new(1))),
    );
    conn.origin = Origin::Webapp;
    conn.host_input = false;
    conn
}

#[tokio::test]
async fn skills_proposals_rpc_enforces_local_native_scope_and_revision_fencing() {
    let home = tempfile::tempdir().unwrap();
    let store = SkillProposalStore::new(
        home.path().join("skills"),
        home.path().join("skill-proposals"),
    )
    .unwrap();
    let p1 = store
        .stage_proposal("p-01", "skill-one", SAFE_SKILL)
        .unwrap();
    let p2 = store
        .stage_proposal("p-02", "skill-two", SAFE_SKILL)
        .unwrap();
    let rev1 = compute_proposal_revision_sha256(&p1);
    let rev2 = compute_proposal_revision_sha256(&p2);

    let chat = test_chat(home.path());
    let web = webapp_conn();
    let native = local_native_conn();

    // Webapp / non-host connection is denied by pre-handler RpcAuthGate (missing SkillProposalManage).
    for method in [
        "skills.proposals.list",
        "skills.proposals.get",
        "skills.proposals.approve",
        "skills.proposals.reject",
    ] {
        let err = chat.call(&web, method, json!({})).await.unwrap_err();
        assert_eq!(err.0, -32003, "{method} must deny webapp caller: {err:?}");
    }

    // Native local connection lists paginated metadata without diffs.
    let page1 = chat
        .call(&native, "skills.proposals.list", json!({ "limit": 1 }))
        .await
        .unwrap();
    assert_eq!(page1["items"].as_array().unwrap().len(), 1);
    assert_eq!(page1["items"][0]["proposal_id"], "p-01");
    assert_eq!(page1["next_cursor"], "p-01");

    // Get with byte cap returns truncated diff; stale revision returns 4090.
    let detail = chat
        .call(
            &native,
            "skills.proposals.get",
            json!({ "proposal_id": "p-01", "expected_revision_sha256": rev1, "max_diff_bytes": 24 }),
        )
        .await
        .unwrap();
    assert_eq!(detail["truncated"], true);

    let stale = chat
        .call(
            &native,
            "skills.proposals.approve",
            json!({ "proposal_id": "p-01", "expected_revision_sha256": "stale" }),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.0, 4090);

    // Approve exact revision succeeds; second approve returns 4009 NotPending.
    let approved = chat
        .call(
            &native,
            "skills.proposals.approve",
            json!({ "proposal_id": "p-01", "expected_revision_sha256": rev1 }),
        )
        .await
        .unwrap();
    assert_eq!(approved["status"], "applied");
    let replay = chat
        .call(
            &native,
            "skills.proposals.approve",
            json!({ "proposal_id": "p-01", "expected_revision_sha256": rev1 }),
        )
        .await
        .unwrap_err();
    assert_eq!(replay.0, 4009);

    // Reject exact revision succeeds; unknown proposal returns 4004; invalid params return 4000.
    let rejected = chat
        .call(
            &native,
            "skills.proposals.reject",
            json!({ "proposal_id": "p-02", "expected_revision_sha256": rev2 }),
        )
        .await
        .unwrap();
    assert_eq!(rejected["status"], "rejected");
    let missing = chat
        .call(
            &native,
            "skills.proposals.get",
            json!({ "proposal_id": "no-such-id" }),
        )
        .await
        .unwrap_err();
    assert_eq!(missing.0, 4004);
    let bad = chat
        .call(&native, "skills.proposals.list", json!({ "limit": "bad" }))
        .await
        .unwrap_err();
    assert_eq!(bad.0, 4000);

    // Independent denial matrix:
    // (a) scoped nonlocal caller (Webapp origin, host_input=true) -> NOT_AVAILABLE
    let (tx_a, _rx_a) = tokio::sync::mpsc::unbounded_channel();
    let mut scoped_nonlocal = Conn::with_gate(
        10,
        tx_a,
        false,
        RpcAuthGate::for_gateway_connection(true, Arc::new(AtomicU64::new(1))),
    );
    scoped_nonlocal.origin = Origin::Webapp;
    scoped_nonlocal.host_input = true;
    assert_eq!(
        chat.call(&scoped_nonlocal, "skills.proposals.list", json!({}))
            .await
            .unwrap_err()
            .0,
        crate::chat::host::NOT_AVAILABLE
    );

    // (b) scoped local caller without host_input -> NOT_AVAILABLE
    let (tx_b, _rx_b) = tokio::sync::mpsc::unbounded_channel();
    let mut scoped_no_host = Conn::with_gate(
        11,
        tx_b,
        false,
        RpcAuthGate::for_gateway_connection(true, Arc::new(AtomicU64::new(1))),
    );
    scoped_no_host.origin = Origin::Local;
    scoped_no_host.host_input = false;
    assert_eq!(
        chat.call(&scoped_no_host, "skills.proposals.list", json!({}))
            .await
            .unwrap_err()
            .0,
        crate::chat::host::NOT_AVAILABLE
    );

    // (c) unscoped local host caller (missing SkillProposalManage) -> -32003
    let (tx_c, _rx_c) = tokio::sync::mpsc::unbounded_channel();
    let mut unscoped_local = Conn::with_gate(
        12,
        tx_c,
        false,
        RpcAuthGate::for_gateway_connection(false, Arc::new(AtomicU64::new(1))),
    );
    unscoped_local.origin = Origin::Local;
    unscoped_local.host_input = true;
    assert_eq!(
        chat.call(&unscoped_local, "skills.proposals.list", json!({}))
            .await
            .unwrap_err()
            .0,
        -32003
    );

    // Live-file drift after `get`: modifying live SKILL.md causes approve to fail and leaves
    // the live file untouched.
    let live_dir = home.path().join("skills").join("skill-drift");
    std::fs::create_dir_all(&live_dir).unwrap();
    let live_file = live_dir.join("SKILL.md");
    std::fs::write(&live_file, SAFE_SKILL).unwrap();
    let p_drift = store
        .stage_proposal(
            "p-drift",
            "skill-drift",
            "---\nname: rpc-demo\ndescription: Updated\n---\n\n# Demo\n\nUpdated.\n",
        )
        .unwrap();
    let rev_drift = compute_proposal_revision_sha256(&p_drift);
    let first_chunk = chat
        .call(
            &native,
            "skills.proposals.get",
            json!({ "proposal_id": "p-drift", "expected_revision_sha256": rev_drift, "max_diff_bytes": 20 }),
        )
        .await
        .unwrap();
    assert_eq!(first_chunk["truncated"], true);
    let next_off = first_chunk["next_offset"].as_u64().unwrap();
    let second_chunk = chat
        .call(
            &native,
            "skills.proposals.get",
            json!({ "proposal_id": "p-drift", "expected_revision_sha256": rev_drift, "diff_offset": next_off, "max_diff_bytes": 4096 }),
        )
        .await
        .unwrap();
    assert_eq!(second_chunk["truncated"], false);
    let external_edit = "---\nname: rpc-demo\ndescription: External\n---\n\n# External\n";
    std::fs::write(&live_file, external_edit).unwrap();
    let drift_err = chat
        .call(
            &native,
            "skills.proposals.approve",
            json!({ "proposal_id": "p-drift", "expected_revision_sha256": rev_drift }),
        )
        .await
        .unwrap_err();
    assert_eq!(drift_err.0, 4090);
    assert_eq!(std::fs::read_to_string(&live_file).unwrap(), external_edit);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_approve_vs_reject_race_allows_exactly_one_winner() {
    let home = tempfile::tempdir().unwrap();
    let store = SkillProposalStore::new(
        home.path().join("skills"),
        home.path().join("skill-proposals"),
    )
    .unwrap();
    let p_race = store
        .stage_proposal("p-race", "skill-race", SAFE_SKILL)
        .unwrap();
    let rev_race = compute_proposal_revision_sha256(&p_race);
    let chat = test_chat(home.path());
    let barrier = Arc::new(tokio::sync::Barrier::new(2));

    let c1 = Arc::clone(&chat);
    let b1 = Arc::clone(&barrier);
    let n1 = local_native_conn();
    let r1 = rev_race.clone();
    let t_approve = tokio::spawn(async move {
        b1.wait().await;
        c1.call(
            &n1,
            "skills.proposals.approve",
            json!({ "proposal_id": "p-race", "expected_revision_sha256": r1 }),
        )
        .await
    });

    let c2 = Arc::clone(&chat);
    let b2 = Arc::clone(&barrier);
    let n2 = local_native_conn();
    let r2 = rev_race;
    let t_reject = tokio::spawn(async move {
        b2.wait().await;
        c2.call(
            &n2,
            "skills.proposals.reject",
            json!({ "proposal_id": "p-race", "expected_revision_sha256": r2 }),
        )
        .await
    });

    let (res_a, res_r) = tokio::join!(t_approve, t_reject);
    let res_a = res_a.unwrap();
    let res_r = res_r.unwrap();
    assert_eq!(
        usize::from(res_a.is_ok()) + usize::from(res_r.is_ok()),
        1,
        "exactly one of concurrent approve/reject must win: approve={res_a:?}, reject={res_r:?}"
    );
}

#[tokio::test]
async fn proposals_rpc_param_validation_cursor_and_error_mapping() {
    let home = tempfile::tempdir().unwrap();
    let store = SkillProposalStore::new(
        home.path().join("skills"),
        home.path().join("skill-proposals"),
    )
    .unwrap();
    let p1 = store.stage_proposal("p-1", "skill-1", SAFE_SKILL).unwrap();
    let _p2 = store.stage_proposal("p-2", "skill-2", SAFE_SKILL).unwrap();
    let _ = compute_proposal_revision_sha256(&p1);
    let chat = test_chat(home.path());
    let native = local_native_conn();

    // Negative integer hits opt_usize Number -> None error path.
    let neg_err = chat
        .call(&native, "skills.proposals.list", json!({ "limit": -1 }))
        .await
        .unwrap_err();
    assert_eq!(neg_err.0, 4000);

    // String cursor succeeds; non-string cursor fails with INVALID_PARAMS.
    let page2 = chat
        .call(
            &native,
            "skills.proposals.list",
            json!({ "limit": 1, "cursor": "p-1" }),
        )
        .await
        .unwrap();
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert_eq!(page2["items"][0]["proposal_id"], "p-2");
    let bad_cursor = chat
        .call(&native, "skills.proposals.list", json!({ "cursor": 123 }))
        .await
        .unwrap_err();
    assert_eq!(bad_cursor.0, 4000);

    // Non-string expected_revision_sha256 fails with INVALID_PARAMS.
    let bad_rev = chat
        .call(
            &native,
            "skills.proposals.get",
            json!({ "proposal_id": "p-1", "expected_revision_sha256": 123 }),
        )
        .await
        .unwrap_err();
    assert_eq!(bad_rev.0, 4000);

    // Error mapping covers InvalidIdentifier and GuardRejected.
    assert_eq!(
        super::map_proposal_error(hermes_skills::ProposalError::InvalidIdentifier(
            "bad".into()
        ))
        .0,
        crate::chat::INVALID_PARAMS
    );
    assert_eq!(
        super::map_proposal_error(hermes_skills::ProposalError::GuardRejected(
            "blocked".into()
        ))
        .0,
        super::GUARD_BLOCKED
    );
    let (storage_code, storage_msg) =
        super::map_proposal_error(hermes_skills::ProposalError::LockBusy("busy".into()));
    assert_eq!(storage_code, super::STORAGE_ERROR);
    assert!(storage_msg.contains("busy"));
}
