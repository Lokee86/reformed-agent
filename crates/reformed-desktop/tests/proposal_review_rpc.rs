//! End-to-end DesktopApp + Fake WebSocket RPC integration tests for PR M2 proposal review.

#[allow(dead_code)]
#[path = "support/chat_helpers.rs"]
mod chat_helpers;
#[allow(dead_code)]
#[path = "support/fake.rs"]
mod fake;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chat_helpers::{ready_with_epoch, rpc_error, rpc_reply, token, wait_until};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use fake::{Behaviour, Fake, Log, Ws};
use futures::{SinkExt, StreamExt};
use reformed_desktop::app::DesktopApp;
use reformed_desktop::bridge::{Bridge, Status, MAX_NOTIFICATIONS};
use reformed_desktop::client::{Client, Options};
use reformed_desktop::proposal_review::ProposalReviewAction;
use reformed_desktop::ui::{AppState, Screen, UiAction};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

fn proposals_rpc_script(
    mut ws: Ws,
    _log: Log,
    _conn_num: usize,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(ready_with_epoch("ep-proposals")).await.unwrap();
        let mut list_calls = 0usize;
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(text.as_str()).unwrap();
            let id = &req["id"];
            let method = req["method"].as_str().unwrap();
            let params = &req["params"];
            match method {
                "session.create" => {
                    ws.send(rpc_reply(id, json!({ "session_id": "sess-p1" })))
                        .await
                        .unwrap();
                }
                "skills.proposals.list" => {
                    list_calls += 1;
                    match params.get("cursor").and_then(Value::as_str) {
                        None if list_calls == 1 => {
                            ws.send(rpc_reply(
                                id,
                                json!({
                                    "items": [{
                                        "proposal_id": "p-1",
                                        "target_skill_id": "skill-a",
                                        "revision_sha256": "rev-1",
                                        "original_sha256": "orig-1",
                                        "proposed_sha256": "prop-1"
                                    }],
                                    "next_cursor": "p-1"
                                }),
                            ))
                            .await
                            .unwrap();
                        }
                        Some("p-1") => {
                            ws.send(rpc_reply(
                                id,
                                json!({
                                    "items": [{
                                        "proposal_id": "p-2",
                                        "target_skill_id": "skill-b",
                                        "revision_sha256": "rev-2",
                                        "original_sha256": null,
                                        "proposed_sha256": "prop-2"
                                    }],
                                    "next_cursor": null
                                }),
                            ))
                            .await
                            .unwrap();
                        }
                        Some("err-list") => {
                            ws.send(rpc_error(id, 4500, "list failed")).await.unwrap();
                        }
                        Some("bad-list") => {
                            ws.send(rpc_reply(id, json!({ "wrong": 1 }))).await.unwrap();
                        }
                        _ => {
                            ws.send(rpc_reply(id, json!({ "items": [], "next_cursor": null })))
                                .await
                                .unwrap();
                        }
                    }
                }
                "skills.proposals.get" => {
                    let pid = params["proposal_id"].as_str().unwrap_or("");
                    let off = params["diff_offset"].as_u64().unwrap_or(0);
                    match pid {
                        "p-1" if off == 0 => {
                            ws.send(rpc_reply(
                                id,
                                json!({
                                    "summary": {
                                        "proposal_id": "p-1",
                                        "target_skill_id": "skill-a",
                                        "revision_sha256": "rev-1",
                                        "original_sha256": "orig-1",
                                        "proposed_sha256": "prop-1"
                                    },
                                    "unified_diff": "+part1\n",
                                    "truncated": true,
                                    "next_offset": 7
                                }),
                            ))
                            .await
                            .unwrap();
                        }
                        "p-1" => {
                            ws.send(rpc_reply(
                                id,
                                json!({
                                    "summary": {
                                        "proposal_id": "p-1",
                                        "target_skill_id": "skill-a",
                                        "revision_sha256": "rev-1",
                                        "original_sha256": "orig-1",
                                        "proposed_sha256": "prop-1"
                                    },
                                    "unified_diff": "+part2",
                                    "truncated": false,
                                    "next_offset": null
                                }),
                            ))
                            .await
                            .unwrap();
                        }
                        "p-2" => {
                            ws.send(rpc_reply(
                                id,
                                json!({
                                    "summary": {
                                        "proposal_id": "p-2",
                                        "target_skill_id": "skill-b",
                                        "revision_sha256": "rev-2",
                                        "original_sha256": null,
                                        "proposed_sha256": "prop-2"
                                    },
                                    "unified_diff": "+p2",
                                    "truncated": false,
                                    "next_offset": null
                                }),
                            ))
                            .await
                            .unwrap();
                        }
                        "p-bad" => {
                            ws.send(rpc_reply(id, json!({ "summary": {} })))
                                .await
                                .unwrap();
                        }
                        "p-nodiff" => {
                            ws.send(rpc_reply(
                                id,
                                json!({
                                    "summary": {
                                        "proposal_id": "p-nodiff",
                                        "target_skill_id": "s",
                                        "revision_sha256": "r",
                                        "proposed_sha256": "p"
                                    }
                                }),
                            ))
                            .await
                            .unwrap();
                        }
                        "p-stall" => {
                            // Never reply so wait_rpc_reply hits bounded timeout.
                        }
                        _ => {
                            ws.send(rpc_error(id, 4004, "not found")).await.unwrap();
                        }
                    }
                }
                "skills.proposals.approve" => {
                    ws.send(rpc_reply(id, json!({ "status": "applied" })))
                        .await
                        .unwrap();
                }
                "skills.proposals.reject" => {
                    let pid = params["proposal_id"].as_str().unwrap_or("");
                    if pid == "p-err-rej" {
                        ws.send(rpc_error(id, 4090, "stale rev")).await.unwrap();
                    } else {
                        ws.send(rpc_reply(id, json!({ "status": "rejected" })))
                            .await
                            .unwrap();
                    }
                }
                _ => {}
            }
        }
    })
}

#[test]
fn desktop_app_drives_proposal_rpc_lifecycle_ui_navigation_and_disconnected_errors() {
    // 1. Disconnected bridge covers all three "Gateway is not connected." paths.
    let mut disc = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(|_cc| DesktopApp::new(AppState::default(), false));
    for act in [
        UiAction::RefreshProposals,
        UiAction::ProposalReview(ProposalReviewAction::Select {
            proposal_id: "p-1".into(),
            revision_sha256: "rev-1".into(),
        }),
        UiAction::ProposalReview(ProposalReviewAction::Approve {
            proposal_id: "p-1".into(),
            revision_sha256: "rev-1".into(),
        }),
    ] {
        disc.state_mut().state_mut().actions.push(act);
        disc.step();
        assert_eq!(
            disc.state_mut().state_mut().proposals.last_error.as_deref(),
            Some("Gateway is not connected.")
        );
    }

    // 2. Live bridge drives full Home -> Proposals -> LoadMore -> Select -> LoadMoreDiff -> Approve -> Reject -> errors -> timeout -> Refresh -> Back.
    let fake = Fake::start(Behaviour::default(), proposals_rpc_script);
    let (client, events) = Client::with_options(Options::default(), || {});
    let bridge = Bridge::from_client(
        client,
        events,
        MAX_NOTIFICATIONS,
        Arc::new(|_| {}),
        Arc::new(|| {}),
    );
    bridge.select_run(1);
    bridge.connect(fake.addr, token(), 1);
    wait_until("connected", || {
        matches!(bridge.status(), Status::Connected { .. })
    });

    let bridge_slot = Arc::new(Mutex::new(Some(bridge)));
    let bridge_for_app = Arc::clone(&bridge_slot);
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            DesktopApp::build_from(&cc.egui_ctx, None, None, false)
                .with_bridge(bridge_for_app.lock().unwrap().take().unwrap())
                .with_verify_timeout(Duration::from_millis(80))
        });

    let wait_idle = |h: &mut Harness<'_, DesktopApp>| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            h.step();
            if !h.state_mut().state_mut().proposals.busy {
                break;
            }
            assert!(Instant::now() < deadline, "proposals stayed busy");
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    harness.step();
    harness.get_by_label("Proposals").click();
    harness.step();
    assert_eq!(harness.state_mut().state_mut().screen, Screen::Proposals);
    wait_idle(&mut harness);
    assert_eq!(harness.state_mut().state_mut().proposals.items.len(), 1);

    harness.get_by_label("Load more").click();
    harness.step();
    wait_idle(&mut harness);
    assert_eq!(harness.state_mut().state_mut().proposals.items.len(), 2);

    harness.get_by_label("skill-a (p-1)").click();
    harness.step();
    wait_idle(&mut harness);
    assert!(
        harness
            .state_mut()
            .state_mut()
            .proposals
            .selected
            .as_ref()
            .unwrap()
            .truncated
    );

    harness.get_by_label("Load more diff").click();
    harness.step();
    wait_idle(&mut harness);
    let sel = harness
        .state_mut()
        .state_mut()
        .proposals
        .selected
        .as_ref()
        .unwrap();
    assert!(!sel.truncated);
    assert_eq!(sel.unified_diff, "+part1\n+part2");

    harness.get_by_label("Approve").click();
    harness.step();
    wait_idle(&mut harness);
    assert!(harness.state_mut().state_mut().proposals.selected.is_none());
    assert_eq!(harness.state_mut().state_mut().proposals.items.len(), 1);

    harness.get_by_label("skill-b (p-2)").click();
    harness.step();
    wait_idle(&mut harness);
    harness.get_by_label("Reject").click();
    harness.step();
    wait_idle(&mut harness);
    assert!(harness.state_mut().state_mut().proposals.items.is_empty());

    for act in [
        UiAction::ProposalReview(ProposalReviewAction::LoadMore {
            cursor: "err-list".into(),
        }),
        UiAction::ProposalReview(ProposalReviewAction::LoadMore {
            cursor: "bad-list".into(),
        }),
        UiAction::ProposalReview(ProposalReviewAction::Select {
            proposal_id: "p-bad".into(),
            revision_sha256: "r".into(),
        }),
        UiAction::ProposalReview(ProposalReviewAction::Select {
            proposal_id: "p-nodiff".into(),
            revision_sha256: "r".into(),
        }),
        UiAction::ProposalReview(ProposalReviewAction::Select {
            proposal_id: "p-missing".into(),
            revision_sha256: "r".into(),
        }),
        UiAction::ProposalReview(ProposalReviewAction::Select {
            proposal_id: "p-stall".into(),
            revision_sha256: "r".into(),
        }),
        UiAction::ProposalReview(ProposalReviewAction::Reject {
            proposal_id: "p-err-rej".into(),
            revision_sha256: "r".into(),
        }),
    ] {
        harness.state_mut().state_mut().actions.push(act);
        harness.step();
        wait_idle(&mut harness);
        assert!(harness
            .state_mut()
            .state_mut()
            .proposals
            .last_error
            .is_some());
    }

    harness.get_by_label("Refresh").click();
    harness.step();
    wait_idle(&mut harness);
    assert!(harness
        .state_mut()
        .state_mut()
        .proposals
        .last_error
        .is_none());
    harness.get_by_label("Back").click();
    harness.step();
    assert_eq!(harness.state_mut().state_mut().screen, Screen::Home);
}
