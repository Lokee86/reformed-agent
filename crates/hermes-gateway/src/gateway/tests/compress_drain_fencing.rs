use super::compress_fencing::{chat_msg, latest_user_text, sent_for, setup_fencing_gateway};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

struct SteerMockControl {
    steered: Mutex<Option<String>>,
}

impl ActiveSessionControl for SteerMockControl {
    fn steer(&self, message: &str) -> bool {
        *self.steered.lock().unwrap() = Some(message.to_string());
        true
    }

    fn take_steer(&self) -> Option<String> {
        self.steered.lock().unwrap().take()
    }
}

async fn install_cancellable_steer_handler(
    gw: &Arc<Gateway>,
    calls: Arc<Mutex<Vec<String>>>,
    entered: Arc<Notify>,
) {
    let gw_ref = gw.clone();
    gw.set_message_handler(Arc::new(move |msgs| {
        let (calls, entered, gw_ref) = (calls.clone(), entered.clone(), gw_ref.clone());
        Box::pin(async move {
            let text = latest_user_text(&msgs);
            calls.lock().unwrap().push(text.clone());
            if text.starts_with("cancel-") {
                let ctrl = Arc::new(SteerMockControl {
                    steered: Mutex::new(None),
                });
                gw_ref
                    .busy_sessions
                    .write()
                    .await
                    .attach_control("test:chat1", ctrl);
                entered.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(format!("ok:{text}"))
        })
    }))
    .await;
}

#[tokio::test]
async fn cancellation_preserves_steer_before_fifo_for_subsequent_turn() {
    let (gw, _, _) = setup_fencing_gateway("steer").await;
    let key = "test:chat1";
    let calls = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    install_cancellable_steer_handler(&gw, calls.clone(), entered.clone()).await;

    let gw_t1 = gw.clone();
    let t1 = tokio::spawn(async move {
        gw_t1
            .route_message(&chat_msg("chat1", "cancel-me", true))
            .await
    });
    entered.notified().await;
    gw.route_message(&chat_msg("chat1", "steered-first", true))
        .await
        .unwrap();
    gw.busy_sessions.write().await.queue_message(
        key,
        Gateway::incoming_to_busy_event(&chat_msg("chat1", "fifo-second", true), "fifo-second"),
    );
    t1.abort();
    assert!(t1.await.is_err());
    assert!(!gw.busy_sessions.read().await.is_active(key));
    assert_eq!(gw.busy_sessions.read().await.pending_len(key), 2);

    gw.route_message(&chat_msg("chat1", "fresh-third", true))
        .await
        .unwrap();
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["cancel-me", "steered-first", "fifo-second", "fresh-third"]
    );
}

#[tokio::test]
async fn cancellation_under_contended_busy_lock_releases_active_and_permit() {
    let (gw, _, _) = setup_fencing_gateway("steer").await;
    let key = "test:chat1";
    let calls = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    install_cancellable_steer_handler(&gw, calls, entered.clone()).await;

    let gw_t = gw.clone();
    let task = tokio::spawn(async move {
        gw_t.route_message(&chat_msg("chat1", "cancel-contended", true))
            .await
    });
    entered.notified().await;
    let busy_read = gw.busy_sessions.read().await;
    task.abort();
    assert!(task.await.is_err());
    drop(busy_read);
    while gw.busy_sessions.read().await.is_active(key) {
        tokio::task::yield_now().await;
    }
    assert!(gw
        .busy_sessions
        .write()
        .await
        .try_claim_compress(key)
        .is_some());
}

#[tokio::test]
async fn drain_continues_after_processing_error_and_early_exit_returning_first_error() {
    let (gw, _, sent) = setup_fencing_gateway("queue").await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (c_ref, e_tx, r_rx) = (calls.clone(), entered.clone(), release.clone());
    gw.set_message_handler(Arc::new(move |msgs| {
        let (c_ref, e_tx, r_rx) = (c_ref.clone(), e_tx.clone(), r_rx.clone());
        Box::pin(async move {
            let text = latest_user_text(&msgs);
            c_ref.lock().unwrap().push(text.clone());
            match text.as_str() {
                "fail-1" => {
                    e_tx.notify_one();
                    r_rx.notified().await;
                    Err(GatewayError::Platform("err-1".into()))
                }
                "fail-4" => Err(GatewayError::Platform("err-4".into())),
                _ => Ok(format!("ok:{text}")),
            }
        })
    }))
    .await;

    let gw_t1 = gw.clone();
    let t1 = tokio::spawn(async move {
        gw_t1
            .route_message(&chat_msg("chat1", "fail-1", true))
            .await
    });
    entered.notified().await;
    for text in ["/status", "ok-3", "fail-4"] {
        let ev = Gateway::incoming_to_busy_event(&chat_msg("chat1", text, true), text);
        gw.busy_sessions
            .write()
            .await
            .queue_message("test:chat1", ev);
    }
    release.notify_one();
    let err = t1.await.unwrap().unwrap_err();
    assert!(err.to_string().contains("err-1"), "{err}");
    assert_eq!(*calls.lock().unwrap(), ["fail-1", "ok-3", "fail-4"]);
    assert!(sent_for(&sent, "chat1").iter().any(|m| m == "ok:ok-3"));
}

#[tokio::test]
async fn drain_yields_at_32_and_completes_all_33_turns() {
    let (gw, _, _) = setup_fencing_gateway("queue").await;
    let count = Arc::new(AtomicUsize::new(0));
    let (gw_ref, cnt) = (gw.clone(), count.clone());
    gw.set_message_handler(Arc::new(move |_| {
        let (gw_ref, cnt) = (gw_ref.clone(), cnt.clone());
        Box::pin(async move {
            if cnt.fetch_add(1, Ordering::SeqCst) == 0 {
                let mut busy = gw_ref.busy_sessions.write().await;
                for i in 1..33 {
                    let t = format!("turn-{i}");
                    busy.queue_message(
                        "test:chat1",
                        Gateway::incoming_to_busy_event(&chat_msg("chat1", &t, true), t),
                    );
                }
            }
            Ok("step".into())
        })
    }))
    .await;
    gw.route_message(&chat_msg("chat1", "turn-0", true))
        .await
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 33);
}

#[tokio::test]
async fn reset_preserves_live_permit_and_coordinator_edge_paths() {
    let mut coord = BusySessionCoordinator::default();
    let ev = |t: &str| MessageEvent::text(t, SessionSource::new("test", "c1", "dm"));
    let live = coord.try_claim_compress("s1").unwrap();
    assert_eq!(live.session_key(), "s1");
    let _ = coord.reset_session("s1");
    assert!(coord.try_claim_compress("s1").is_none());
    drop(live);
    let _ = coord.reset_session("s1");

    let p1 = coord.try_claim_compress("s1").unwrap();
    coord.mark_active("s1", None);
    assert!(matches!(
        coord.enter_turn_with_permit(
            p1,
            TurnInput {
                event: ev("a"),
                mode: BusyInputMode::Queue,
                origin_generation: None,
            },
        ),
        TurnAdmission::Handled(_)
    ));

    coord.queue_message("s2", ev("queued"));
    let res = coord.reserve_next_pending("s2").unwrap();
    let p2 = coord.try_claim_exclusive_turn("s2").unwrap();
    coord.complete_active("s2", ProcessingOutcome::Success);
    assert!(matches!(
        coord.enter_reserved_turn_with_permit(p2, res.token + 99),
        TurnAdmission::Invalidated(_)
    ));
    let p3 = coord.try_claim_exclusive_turn("s2").unwrap();
    assert!(matches!(
        coord.enter_reserved_turn_with_permit(p3, res.token),
        TurnAdmission::Handled(_)
    ));
    assert!(!coord.release_reserved_head("s2", res.token));
    assert!(coord.consume_reserved_head("s2", res.token).is_none());

    let ctrl = Arc::new(SteerMockControl {
        steered: Mutex::new(Some("stale-steer".into())),
    });
    coord.attach_control("s2", ctrl.clone());
    coord.invalidate_pending_on_reset("s2", None, &SessionGeneration::default());
    assert!(ctrl.take_steer().is_none());
    assert!(coord.try_claim_exclusive_turn("s2").is_err());
    coord.complete_active("s2", ProcessingOutcome::Success);
    assert!(coord.try_claim_exclusive_turn("s2").is_ok());
}

#[tokio::test]
async fn cancel_during_turn_guard_complete_still_clears_active_and_permit() {
    let (gw, _, _) = setup_fencing_gateway("queue").await;
    let key = "test:chat1";
    let permit = gw
        .busy_sessions
        .write()
        .await
        .try_claim_exclusive_turn(key)
        .unwrap();
    let guard = ActiveTurnGuard::new(Arc::clone(&gw.busy_sessions), key.into(), permit);
    let busy_read = gw.busy_sessions.read().await;
    let complete_task =
        tokio::spawn(async move { guard.complete(ProcessingOutcome::Success).await });
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    complete_task.abort();
    assert!(complete_task.await.is_err());
    drop(busy_read);
    while gw.busy_sessions.read().await.is_active(key) {
        tokio::task::yield_now().await;
    }
    assert!(gw
        .busy_sessions
        .write()
        .await
        .try_claim_compress(key)
        .is_some());
}

async fn install_recording_pause_handler(
    gw: &Gateway,
    calls: Arc<Mutex<Vec<String>>>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
) {
    gw.set_message_handler(Arc::new(move |msgs| {
        let (calls, entered, release) = (calls.clone(), entered.clone(), release.clone());
        Box::pin(async move {
            let text = latest_user_text(&msgs);
            calls.lock().unwrap().push(text.clone());
            if text == "first" {
                entered.notify_one();
                release.notified().await;
            }
            Ok(format!("ok:{text}"))
        })
    }))
    .await;
}

#[tokio::test]
async fn cancel_during_replay_handoff_preserves_queued_event_and_next_turn_drains() {
    let (gw, _, _) = setup_fencing_gateway("queue").await;
    let key = "test:chat1";
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    install_recording_pause_handler(&gw, calls.clone(), entered.clone(), release.clone()).await;

    let gw_t1 = gw.clone();
    let t1 = tokio::spawn(async move {
        gw_t1
            .route_message(&chat_msg("chat1", "first", false))
            .await
    });
    entered.notified().await;
    gw.route_message(&chat_msg("chat1", "second", true))
        .await
        .unwrap();
    let dm_hold = gw.dm_manager.write().await;
    release.notify_one();
    while {
        let busy = gw.busy_sessions.read().await;
        busy.is_active(key) || !busy.is_head_reserved(key)
    } {
        tokio::task::yield_now().await;
    }
    t1.abort();
    assert!(t1.await.is_err());
    drop(dm_hold);
    assert!(!gw.busy_sessions.read().await.is_head_reserved(key));
    assert_eq!(gw.busy_sessions.read().await.pending_len(key), 1);

    gw.route_message(&chat_msg("chat1", "third", true))
        .await
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), ["first", "second", "third"]);
}

#[tokio::test]
async fn reset_during_replay_handoff_invalidates_reserved_head() {
    let (gw, _, _) = setup_fencing_gateway("queue").await;
    let key = "test:chat1";
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    install_recording_pause_handler(&gw, calls.clone(), entered.clone(), release.clone()).await;

    let gw_t1 = gw.clone();
    let t1 = tokio::spawn(async move {
        gw_t1
            .route_message(&chat_msg("chat1", "first", false))
            .await
    });
    entered.notified().await;
    gw.route_message(&chat_msg("chat1", "stale-q", true))
        .await
        .unwrap();
    let dm_hold = gw.dm_manager.write().await;
    release.notify_one();
    while !gw.busy_sessions.read().await.is_head_reserved(key) {
        tokio::task::yield_now().await;
    }
    gw.route_message(&chat_msg("chat1", "/reset", false))
        .await
        .unwrap();
    drop(dm_hold);
    t1.await.unwrap().unwrap();
    assert_eq!(*calls.lock().unwrap(), ["first"]);
}

#[test]
fn guards_dropped_outside_runtime_and_contended_pending_guard_release() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let busy = Arc::new(RwLock::new(BusySessionCoordinator::default()));
    let permit = rt.block_on(async { busy.write().await.try_claim_exclusive_turn("s").unwrap() });
    let token = rt.block_on(async {
        let mut b = busy.write().await;
        b.queue_message(
            "s",
            MessageEvent::text("m", SessionSource::new("t", "c", "dm")),
        );
        b.reserve_next_pending("s").unwrap().token
    });
    let _read = busy.try_read().unwrap();
    drop(ActiveTurnGuard::new(Arc::clone(&busy), "s".into(), permit));
    drop(PendingHeadGuard::new(
        Arc::clone(&busy),
        "s".into(),
        token,
        None,
    ));
    drop(_read);

    rt.block_on(async {
        let busy_read = busy.read().await;
        drop(PendingHeadGuard::new(
            Arc::clone(&busy),
            "s".into(),
            token,
            None,
        ));
        drop(busy_read);
        while busy.read().await.is_head_reserved("s") {
            tokio::task::yield_now().await;
        }
        assert_eq!(busy.read().await.pending_len("s"), 1);

        let mut cfg = GatewayConfig::default();
        cfg.display.busy_ack_enabled = Some(false);
        let gw = Gateway::new(
            Arc::new(SessionManager::new(SessionConfig::default())),
            DmManager::with_pair_behavior(),
            cfg,
        );
        gw.send_busy_ack_if_enabled(&chat_msg("chat1", "q", true), Some("ack".into()))
            .await
            .unwrap();
    });
}

#[tokio::test]
async fn stale_generation_releases_turn_guard_and_compress_outcomes_format() {
    let (gw, sessions, _) = setup_fencing_gateway("queue").await;
    let key = "test:chat1";
    let rt_hold = gw.runtime_state.write().await;
    let gw_stale = gw.clone();
    let stale_task = tokio::spawn(async move {
        gw_stale
            .route_message(&chat_msg("chat1", "stale", true))
            .await
    });
    while !gw.busy_sessions.read().await.is_active(key) {
        tokio::task::yield_now().await;
    }
    sessions.reset_session(key).await;
    drop(rt_hold);
    stale_task.await.unwrap().unwrap();
    assert!(!gw.busy_sessions.read().await.is_active(key));

    assert!(gw
        .apply_command_result(
            &chat_msg("chat1", "/compress", true),
            key,
            GatewayCommandResult::CompressContext(String::new()),
            None,
            None,
        )
        .await
        .unwrap());
    assert!(
        Gateway::format_compression_outcome(CompressionOutcome::HistoryChanged).contains("changed")
    );
    assert!(
        Gateway::format_compression_outcome(CompressionOutcome::Unchanged).contains("Removed 0")
    );
    assert!(
        Gateway::format_compression_outcome(CompressionOutcome::Compressed {
            removed_messages: 3,
            summary_warning: Some("warn".into()),
        })
        .contains("warn")
    );
}
