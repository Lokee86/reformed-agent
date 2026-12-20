//! Headless egui_kittest tests for PR M2 plain-text skill proposal review panel.

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use reformed_desktop::app::{
    apply_proposal_outcome, proposal_get_rpc_params, proposal_mutation_rpc_params,
    ProposalRpcOutcome,
};
use reformed_desktop::proposal_review::{
    sanitize_plain_text, show_proposal_review_panel, ProposalDetailView, ProposalReviewAction,
    ProposalReviewState, ProposalSummaryItem,
};

struct PanelHarnessState {
    review: ProposalReviewState,
    last_action: Option<ProposalReviewAction>,
}

fn render_panel(ui: &mut eframe::egui::Ui, state: &mut PanelHarnessState) {
    if let Some(action) = show_proposal_review_panel(ui, &state.review) {
        state.last_action = Some(action);
    }
}

#[test]
fn plain_text_proposal_panel_gates_approve_on_full_diff_and_sanitizes_output() {
    let item = ProposalSummaryItem {
        proposal_id: "p-01".into(),
        target_skill_id: "skill-a".into(),
        revision_sha256: "éééééééééééé0123456789".into(),
        original_sha256: None,
        proposed_sha256: "1111".into(),
    };
    let raw_diff = "--- /dev/null\n+++ b/SKILL.md\n+<script>alert(1)</script>\u{202E}rlo\u{2066}iso\u{2028}ls\u{2029}ps";
    let expected_diff = sanitize_plain_text(raw_diff);
    assert!(expected_diff.contains("<script>alert(1)</script>"));
    assert!(expected_diff.contains("\\u{202e}"));
    assert!(expected_diff.contains("\\u{2066}"));
    assert!(expected_diff.contains("\\u{2028}"));
    assert!(expected_diff.contains("\\u{2029}"));

    let state = PanelHarnessState {
        review: ProposalReviewState {
            items: vec![item.clone()],
            next_cursor: Some("p-01".into()),
            selected: Some(ProposalDetailView {
                summary: item.clone(),
                unified_diff: raw_diff.into(),
                truncated: true,
                next_offset: Some(64),
            }),
            busy: false,
            last_error: Some("stale\u{202E}err\u{2028}line".into()),
        },
        last_action: None,
    };

    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(render_panel, state);
    harness.run();

    assert!(harness
        .query_by_label("Diff truncated — load full diff before approving.")
        .is_some());
    assert!(harness
        .query_by_label("Proposal error: stale\\u{202e}err\\u{2028}line")
        .is_some());
    assert!(harness.query_by_label(expected_diff.as_str()).is_some());

    harness.get_by_label("Approve").click();
    harness.run();
    assert_eq!(harness.state().last_action, None);

    harness.get_by_label("Load more diff").click();
    harness.run();
    assert_eq!(
        harness.state().last_action,
        Some(ProposalReviewAction::LoadMoreDiff {
            proposal_id: "p-01".into(),
            revision_sha256: item.revision_sha256.clone(),
            offset: 64,
        })
    );

    harness.get_by_label("Reject").click();
    harness.run();
    assert_eq!(
        harness.state().last_action,
        Some(ProposalReviewAction::Reject {
            proposal_id: "p-01".into(),
            revision_sha256: item.revision_sha256.clone(),
        })
    );

    // Truncated detail with no next_offset shows truncation notice without a Load more button.
    harness.state_mut().review.selected = Some(ProposalDetailView {
        summary: item.clone(),
        unified_diff: raw_diff.into(),
        truncated: true,
        next_offset: None,
    });
    harness.run();
    assert!(harness
        .query_by_label("Diff truncated — load full diff before approving.")
        .is_some());
    assert!(harness.query_by_label("Load more diff").is_none());

    assert!(harness.state_mut().review.append_diff_chunk(
        &item.revision_sha256,
        "\n+end",
        false,
        None
    ));
    harness.state_mut().last_action = None;
    harness.run();
    harness.get_by_label("Approve").click();
    harness.run();
    assert_eq!(
        harness.state().last_action,
        Some(ProposalReviewAction::Approve {
            proposal_id: "p-01".into(),
            revision_sha256: item.revision_sha256.clone(),
        })
    );
}

#[test]
fn late_rpc_outcome_cannot_overwrite_newer_selection_and_params_bind_revision() {
    let params = proposal_get_rpc_params("p-1", "rev-1", 128);
    assert_eq!(params["expected_revision_sha256"], "rev-1");
    assert_eq!(params["diff_offset"], 128);
    let mut_params = proposal_mutation_rpc_params("p-1", "rev-1");
    assert_eq!(mut_params["expected_revision_sha256"], "rev-1");

    let item_a = ProposalSummaryItem {
        proposal_id: "p-a".into(),
        target_skill_id: "skill-a".into(),
        revision_sha256: "rev-a".into(),
        original_sha256: None,
        proposed_sha256: "ha".into(),
    };
    let item_b = ProposalSummaryItem {
        proposal_id: "p-b".into(),
        target_skill_id: "skill-b".into(),
        revision_sha256: "rev-b".into(),
        original_sha256: None,
        proposed_sha256: "hb".into(),
    };
    let mut state = ProposalReviewState::default();
    assert!(apply_proposal_outcome(
        &mut state,
        2,
        ProposalRpcOutcome::Get {
            req_seq: 2,
            append_diff: false,
            expected_revision_sha256: Some("rev-b".into()),
            result: Ok(ProposalDetailView {
                summary: item_b,
                unified_diff: "+b".into(),
                truncated: false,
                next_offset: None,
            }),
        },
    ));
    assert!(!apply_proposal_outcome(
        &mut state,
        2,
        ProposalRpcOutcome::Get {
            req_seq: 1,
            append_diff: false,
            expected_revision_sha256: Some("rev-a".into()),
            result: Ok(ProposalDetailView {
                summary: item_a,
                unified_diff: "+a".into(),
                truncated: false,
                next_offset: None,
            }),
        },
    ));
    assert_eq!(state.selected.as_ref().unwrap().summary.proposal_id, "p-b");
    assert!(!state.append_diff_chunk("rev-a", "+stale", false, None));
}

#[test]
fn empty_and_busy_states_render_cleanly() {
    let empty = PanelHarnessState {
        review: ProposalReviewState::default(),
        last_action: None,
    };
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(render_panel, empty);
    harness.run();
    assert!(harness
        .query_by_label("No pending skill proposals.")
        .is_some());

    assert!(!harness
        .state_mut()
        .review
        .append_diff_chunk("rev-none", "+x", false, None));

    let item = ProposalSummaryItem {
        proposal_id: "p-busy".into(),
        target_skill_id: "skill-busy".into(),
        revision_sha256: "rev-busy".into(),
        original_sha256: None,
        proposed_sha256: "hb".into(),
    };
    let busy_state = PanelHarnessState {
        review: ProposalReviewState {
            items: vec![item.clone()],
            next_cursor: None,
            selected: Some(ProposalDetailView {
                summary: item,
                unified_diff: "+busy".into(),
                truncated: false,
                next_offset: None,
            }),
            busy: true,
            last_error: None,
        },
        last_action: None,
    };
    let mut busy_harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(render_panel, busy_state);
    busy_harness.run();
    assert!(busy_harness.query_by_label("Working...").is_some());
}
