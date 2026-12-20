use super::*;

#[path = "system_notes.rs"]
mod system_notes;

#[derive(Default)]
struct PauseHook {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl HookHandler for PauseHook {
    async fn handle(&self, _event: &HookEvent) -> Result<(), String> {
        self.entered.notify_one();
        self.resume.notified().await;
        Ok(())
    }

    fn name(&self) -> &str {
        "pause-hook"
    }
}

#[tokio::test]
async fn completed_old_turn_leaves_replacement_transcript_intact() {
    use hermes_tools::gateway_approval::{self, GatewayApprovalBinding, Resolution};

    for streaming_enabled in [false, true] {
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let mut dm = DmManager::with_pair_behavior();
        dm.authorize_user("user1");
        let gateway = Gateway::new(
            manager.clone(),
            dm,
            GatewayConfig {
                streaming_enabled,
                ..GatewayConfig::default()
            },
        );
        gateway
            .register_adapter(
                "test",
                Arc::new(TestAdapter {
                    messages: Arc::default(),
                }),
            )
            .await;
        let pause = Arc::new(PauseHook::default());
        let handler: MessageHandlerWithContext = Arc::new({
            let pause = pause.clone();
            move |_, context| {
                let pause = pause.clone();
                Box::pin(async move {
                    let permissions = GatewayApprovalBinding {
                        session_key: context.session_key,
                        user_id: context.user_id,
                        generation: context.session_generation.unwrap(),
                        notify: gateway_approval::notify_with(|_| async {
                            panic!("A retired turn tried to send a new approval prompt")
                        }),
                    };
                    pause.entered.notify_one();
                    pause.resume.notified().await;
                    let error = gateway_approval::authorise(
                        &permissions,
                        "echo fixture",
                        &serde_json::json!({"command": "echo fixture"}),
                    )
                    .await
                    .unwrap_err();
                    assert!(error.contains("conversation has ended"), "{error}");
                    assert_eq!(
                        gateway_approval::approve(&permissions.session_key, &permissions.user_id),
                        Resolution::NothingPending
                    );
                    Ok("old answer".into())
                })
            }
        });
        gateway
            .set_message_handler_with_context(handler.clone())
            .await;
        gateway
            .set_streaming_handler_with_context(Arc::new(move |messages, context, _| {
                handler(messages, context)
            }))
            .await;

        let incoming = test_incoming("old question");
        let key =
            manager.compose_session_key(&incoming.platform, &incoming.chat_id, &incoming.user_id);
        let mut old = std::pin::pin!(gateway.route_message(&incoming));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                () = pause.entered.notified() => {}
                result = &mut old => panic!("turn completed before its model response: {result:?}"),
            }
            gateway
                .route_message(&test_incoming("/reset"))
                .await
                .unwrap();
            manager
                .add_message(&key, Message::user("replacement question"))
                .await;
            pause.resume.notify_one();
            old.await.unwrap();
        })
        .await
        .expect("turn and reset did not finish");
        let messages = manager.get_messages(&key).await;
        assert_eq!(messages.len(), 1, "streaming_enabled={streaming_enabled}");
        assert_eq!(
            messages[0].content,
            Message::user("replacement question").content
        );
    }
}

#[tokio::test]
async fn committed_reset_delivers_all_hooks_after_request_cancellation() {
    use hermes_tools::gateway_approval::{self, GatewayApprovalBinding, Resolution};

    let manager = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default());
    let pause = Arc::new(PauseHook::default());
    let mut hooks = HookRegistry::new();
    let completed = Arc::new(PauseHook::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    hooks.register_in_process("session:end", pause.clone());
    for event in ["on_session_finalize", "session:reset", "on_session_reset"] {
        hooks.register_in_process(event, Arc::new(RecordingHook { seen: seen.clone() }));
    }
    hooks.register_in_process("on_session_reset", completed.clone());
    gateway.set_hook_registry(Arc::new(hooks)).await;
    let mut reset = test_incoming("/reset");
    reset.chat_id = "paused-reset-approval".into();
    let key = manager.compose_session_key(&reset.platform, &reset.chat_id, &reset.user_id);
    let before = manager
        .get_or_create_session(&reset.platform, &reset.chat_id, &reset.user_id)
        .await;
    let binding = GatewayApprovalBinding {
        session_key: key.clone(),
        user_id: reset.user_id.clone(),
        generation: Default::default(),
        notify: gateway_approval::notify_with(|_| async { true }),
    };
    let command = "echo fixture";
    let error =
        gateway_approval::authorise(&binding, command, &serde_json::json!({"command": command}))
            .await
            .unwrap_err();
    assert!(error.contains("shown it"), "{error}");

    {
        let mut request = std::pin::pin!(gateway.apply_command_result(
            &reset,
            &key,
            GatewayCommandResult::ResetSession("fixture response".into()),
            None,
            None,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                () = pause.entered.notified() => {}
                result = &mut request => panic!("reset completed before its hook: {result:?}"),
            }
        })
        .await
        .expect("reset never reached its post-transition hook");
        assert_ne!(manager.get_session(&key).await.unwrap().id, before.id);
    }
    pause.resume.notify_one();
    assert_eq!(
        gateway_approval::approve(&key, &reset.user_id),
        Resolution::NothingPending,
        "a reset session retained its previous gateway approval"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        completed.entered.notified(),
    )
    .await
    .expect("committed reset lost lifecycle callbacks after cancellation");
    completed.resume.notify_one();
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.iter()
            .map(|(event, _)| event.as_str())
            .collect::<Vec<_>>(),
        ["on_session_finalize", "session:reset", "on_session_reset"],
    );
    assert_eq!(seen[0].1["session_id"], before.id);
}

#[tokio::test]
async fn committed_policy_reset_delivers_all_hooks_after_request_cancellation() {
    let manager = Arc::new(SessionManager::new(SessionConfig {
        reset_policy: hermes_config::SessionResetPolicy::Idle { timeout_minutes: 0 },
        ..SessionConfig::default()
    }));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default());
    let pause = Arc::new(PauseHook::default());
    let completed = Arc::new(PauseHook::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process("on_session_finalize", pause.clone());
    for event in ["on_session_finalize", "session:start"] {
        hooks.register_in_process(event, Arc::new(RecordingHook { seen: seen.clone() }));
    }
    hooks.register_in_process("session:start", completed.clone());
    gateway.set_hook_registry(Arc::new(hooks)).await;

    let mut request = test_incoming("/help");
    request.chat_id = "paused-policy-reset".into();
    let key = manager.compose_session_key(&request.platform, &request.chat_id, &request.user_id);
    let before = manager
        .get_or_create_session(&request.platform, &request.chat_id, &request.user_id)
        .await;
    manager
        .add_message(&key, Message::user("previous message"))
        .await;
    {
        let mut pending = std::pin::pin!(gateway.route_message(&request));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                () = pause.entered.notified() => {}
                result = &mut pending => panic!("Admission completed before its hook: {result:?}"),
            }
        })
        .await
        .expect("Policy reset never reached its post-transition hook");
        assert!(manager.get_messages(&key).await.is_empty());
    }

    pause.resume.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        completed.entered.notified(),
    )
    .await
    .expect("Committed policy reset lost lifecycle callbacks after cancellation");
    completed.resume.notify_one();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "on_session_finalize");
    assert_eq!(seen[0].1["session_id"], before.id);
    assert_eq!(seen[1].0, "session:start");
    assert_eq!(seen[1].1["reason"], "auto_reset");
}

#[tokio::test]
async fn delayed_yolo_cannot_restore_permissions_after_reset_or_switch() {
    use hermes_tools::approval;

    for (chat_id, transition) in [
        ("delayed-yolo-reset", "/reset"),
        ("delayed-yolo-switch", "/sessions test:permission-target"),
    ] {
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let mut dm = DmManager::with_pair_behavior();
        dm.add_admin("user1");
        let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default());
        let sent = Arc::new(Mutex::new(Vec::new()));
        gateway
            .register_adapter(
                "test",
                Arc::new(TestAdapter {
                    messages: sent.clone(),
                }),
            )
            .await;
        let pause = Arc::new(PauseHook::default());
        let mut hooks = HookRegistry::new();
        hooks.register_in_process("command:yolo", pause.clone());
        gateway.set_hook_registry(Arc::new(hooks)).await;
        let mut command = test_incoming("/yolo");
        command.chat_id = chat_id.into();
        let key = manager.compose_session_key(&command.platform, chat_id, &command.user_id);
        manager
            .get_or_create_session(&command.platform, "permission-target", &command.user_id)
            .await;
        manager
            .add_message("test:permission-target", Message::user("switched history"))
            .await;
        approval::approve_session(&key, "previous permission");

        let mut pending = std::pin::pin!(gateway.route_message(&command));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                () = pause.entered.notified() => {}
                result = &mut pending => panic!("YOLO completed before its hook: {result:?}"),
            }
        })
        .await
        .expect("YOLO never reached its hook");
        let before = manager.get_session(&key).await.unwrap();
        let mut replacement = command.clone();
        replacement.text = transition.into();
        gateway.route_message(&replacement).await.unwrap();
        let after = manager.get_session(&key).await.unwrap();
        if transition == "/reset" {
            assert_ne!(after.id, before.id);
        } else {
            assert_eq!(after.id, before.id);
            assert_eq!(after.messages.len(), 1);
        }
        pause.resume.notify_one();
        pending.await.unwrap();
        let enabled = approval::is_session_yolo_enabled(&key);
        let approved = approval::is_approved(&key, "previous permission");
        approval::clear_session(&key);
        assert!(!enabled, "delayed YOLO enabled bypass after {transition}");
        assert!(!approved, "{transition} retained previous permissions");
        assert!(sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("conversation changed"));
    }
}

#[tokio::test]
async fn switching_conversations_preserves_the_destination_title() {
    let manager = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default());
    let sent = Arc::new(Mutex::new(Vec::new()));
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: sent.clone(),
            }),
        )
        .await;
    let pause = Arc::new(PauseHook::default());
    let title_events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process("command:title", pause.clone());
    hooks.register_in_process(
        "session:title",
        Arc::new(RecordingHook {
            seen: title_events.clone(),
        }),
    );
    gateway.set_hook_registry(Arc::new(hooks)).await;

    let mut command = test_incoming("/title Previous conversation");
    command.chat_id = "source-title".into();
    let current_key =
        manager.compose_session_key(&command.platform, &command.chat_id, &command.user_id);
    manager
        .get_or_create_session(&command.platform, "destination-title", &command.user_id)
        .await;
    manager
        .add_message(
            "test:destination-title",
            Message::user("destination history"),
        )
        .await;
    manager
        .set_title("test:destination-title", "Destination")
        .await;

    let mut pending = std::pin::pin!(gateway.route_message(&command));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            () = pause.entered.notified() => {}
            result = &mut pending => panic!("Title completed before its hook: {result:?}"),
        }
    })
    .await
    .expect("Title never reached its hook");
    let replacement = IncomingMessage {
        text: "/sessions test:destination-title".into(),
        ..command.clone()
    };
    gateway.route_message(&replacement).await.unwrap();
    pause.resume.notify_one();
    pending.await.unwrap();

    assert_eq!(
        manager.get_title(&current_key).await.as_deref(),
        Some("Destination")
    );
    assert!(title_events.lock().unwrap().is_empty());
    assert!(sent
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .contains("conversation changed"));
}

#[tokio::test]
async fn switching_conversations_retires_the_previous_browser_on_commit() {
    use hermes_tools::backends::browser::unavailable_browser_backend;
    use hermes_tools::session_browsers::{BrowserReleaseQueue, SessionBrowsers};

    let browsers = SessionBrowsers::new(|| unavailable_browser_backend("fixture browser"));
    let queue = BrowserReleaseQueue::start(browsers.clone());
    let retirer = queue.retirer();
    let manager = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default())
        .with_browser_retirement(retirer.clone());
    let sent = Arc::new(Mutex::new(Vec::new()));
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: sent.clone(),
            }),
        )
        .await;
    let (send, mut turns) = tokio::sync::mpsc::unbounded_channel();
    gateway
        .set_message_handler_with_context(Arc::new(move |_, context| {
            send.send(context.browser.unwrap()).unwrap();
            Box::pin(async { Ok("fixture response".into()) })
        }))
        .await;
    let mut incoming = test_incoming("Open original conversation");
    incoming.chat_id = "browser-switch-source".into();
    let key = manager.compose_session_key(&incoming.platform, &incoming.chat_id, &incoming.user_id);
    gateway.route_message(&incoming).await.unwrap();
    manager.set_title(&key, "Original").await;
    let original = turns.try_recv().unwrap();
    let snapshot_error = |lease: BrowserLease| async move {
        lease.tool_overrides()["browser_snapshot"]
            .execute(serde_json::json!({}))
            .await
            .unwrap_err()
            .to_string()
    };
    assert!(snapshot_error(original.clone())
        .await
        .contains("fixture browser"));

    let target = "browser-switch-destination";
    let target_key = manager.compose_session_key(&incoming.platform, target, &incoming.user_id);
    manager
        .get_or_create_session(&incoming.platform, target, &incoming.user_id)
        .await;
    manager
        .add_message(&target_key, Message::user("Destination history"))
        .await;
    manager.set_title(&target_key, "Destination").await;
    let switching = IncomingMessage {
        text: format!("/sessions {target_key}"),
        ..incoming.clone()
    };
    let sent_before_switch = sent.lock().unwrap().len();
    let mut slots = Vec::new();
    while let Some(slot) = retirer.try_reserve().unwrap() {
        slots.push(slot);
    }
    assert!(!slots.is_empty());
    {
        let mut pending = std::pin::pin!(gateway.route_message(&switching));
        assert!(futures::poll!(pending.as_mut()).is_pending());
    }
    assert_eq!(sent.lock().unwrap().len(), sent_before_switch);
    assert_eq!(manager.get_title(&key).await.as_deref(), Some("Original"));
    assert!(snapshot_error(original.clone())
        .await
        .contains("fixture browser"));

    drop(slots);
    gateway.route_message(&switching).await.unwrap();
    assert_eq!(
        manager.get_title(&key).await.as_deref(),
        Some("Destination")
    );
    let error = snapshot_error(original).await;
    assert!(error.contains("browser was closed"), "{error}");
    gateway.route_message(&incoming).await.unwrap();
    let current = turns.try_recv().unwrap();
    let error = snapshot_error(current).await;
    assert!(error.contains("fixture browser"), "{error}");
    browsers.close_all().await;
    queue.drain().await.unwrap();
}

#[tokio::test]
async fn delayed_approval_commands_cannot_resolve_the_replacement_conversation() {
    use hermes_tools::gateway_approval::{self, GatewayApprovalBinding, Resolution};

    for (chat_id, action) in [("delayed-approve", "/approve"), ("delayed-deny", "/deny")] {
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let mut dm = DmManager::with_pair_behavior();
        dm.authorize_user("user1");
        let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default());
        gateway
            .register_adapter(
                "test",
                Arc::new(TestAdapter {
                    messages: Arc::default(),
                }),
            )
            .await;
        let pause = Arc::new(PauseHook::default());
        let mut hooks = HookRegistry::new();
        hooks.register_in_process(format!("command:{}", &action[1..]), pause.clone());
        gateway.set_hook_registry(Arc::new(hooks)).await;
        let mut command = test_incoming(action);
        command.chat_id = chat_id.into();
        let key = manager.compose_session_key(&command.platform, chat_id, &command.user_id);

        let mut pending = std::pin::pin!(gateway.route_message(&command));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                () = pause.entered.notified() => {}
                result = &mut pending => panic!("{action} completed before its hook: {result:?}"),
            }
        })
        .await
        .expect("approval command never reached its hook");
        let mut reset = command.clone();
        reset.text = "/reset".into();
        gateway.route_message(&reset).await.unwrap();
        let binding = GatewayApprovalBinding {
            session_key: key.clone(),
            user_id: command.user_id.clone(),
            generation: Default::default(),
            notify: gateway_approval::notify_with(|_| async { true }),
        };
        let fixture_command = "echo fixture";
        let error = gateway_approval::authorise(
            &binding,
            fixture_command,
            &serde_json::json!({"command": fixture_command}),
        )
        .await
        .unwrap_err();
        assert!(error.contains("shown it"), "{error}");

        pause.resume.notify_one();
        let result = pending.await;
        let resolution = gateway_approval::deny(&key, &command.user_id);
        gateway_approval::clear(&key);
        assert_eq!(
            resolution,
            Resolution::Resolved,
            "delayed {action} consumed the replacement approval"
        );
        result.unwrap();
    }
}

#[tokio::test]
async fn automatic_reset_clears_previous_approval_bypass() {
    use hermes_tools::approval;

    let manager = Arc::new(SessionManager::new(SessionConfig {
        reset_policy: hermes_config::SessionResetPolicy::Idle { timeout_minutes: 0 },
        ..SessionConfig::default()
    }));
    let mut dm = DmManager::with_pair_behavior();
    dm.add_admin("user1");
    let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default());
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: Arc::default(),
            }),
        )
        .await;

    let mut message = test_incoming("/yolo");
    message.chat_id = "automatic-reset-permissions".into();
    let key = manager.compose_session_key(&message.platform, &message.chat_id, &message.user_id);
    gateway.route_message(&message).await.unwrap();
    assert!(approval::is_session_yolo_enabled(&key));
    approval::approve_session(&key, "fixture");

    message.text = "/help".into();
    gateway.route_message(&message).await.unwrap();
    let enabled = approval::is_session_yolo_enabled(&key);
    let approved = approval::is_approved(&key, "fixture");
    approval::clear_session(&key);
    assert!(
        !enabled && !approved,
        "automatic reset kept previous permissions"
    );
}

#[tokio::test]
async fn expiry_clears_all_pending_approvals_before_finalizing_any_session() {
    assert_expiry_batch_retires_before_hooks(false).await;
    assert_expiry_batch_retires_before_hooks(true).await;
}

async fn assert_expiry_batch_retires_before_hooks(with_browser: bool) {
    use hermes_tools::backends::browser::unavailable_browser_backend;
    use hermes_tools::gateway_approval::{self, GatewayApprovalBinding, Resolution};
    use hermes_tools::session_browsers::{BrowserReleaseQueue, SessionBrowsers};

    let manager = Arc::new(SessionManager::new(SessionConfig {
        reset_policy: hermes_config::SessionResetPolicy::Idle { timeout_minutes: 0 },
        ..SessionConfig::default()
    }));
    let gateway = Gateway::new(
        manager.clone(),
        DmManager::with_pair_behavior(),
        GatewayConfig::default(),
    );
    let browsers = SessionBrowsers::new(|| unavailable_browser_backend("fixture browser"));
    let queue = with_browser.then(|| BrowserReleaseQueue::start(browsers.clone()));
    let gateway = if let Some(queue) = &queue {
        gateway.with_browser_retirement(queue.retirer())
    } else {
        gateway
    };
    let pause = Arc::new(PauseHook::default());
    let mut hooks = HookRegistry::new();
    hooks.register_in_process("on_session_finalize", pause.clone());
    gateway.set_hook_registry(Arc::new(hooks)).await;

    let mut keys = Vec::new();
    for chat in ["expire-first-permissions", "expire-second-permissions"] {
        manager.get_or_create_session("test", chat, "user1").await;
        let key = manager.compose_session_key("test", chat, "user1");
        let binding = GatewayApprovalBinding {
            session_key: key.clone(),
            user_id: "user1".to_string(),
            generation: Default::default(),
            notify: gateway_approval::notify_with(|_| async { true }),
        };
        gateway_approval::authorise(
            &binding,
            "echo fixture",
            &serde_json::json!({"command": "echo fixture"}),
        )
        .await
        .expect_err("fixture command should require approval");
        keys.push(key);
    }

    let mut expiry = std::pin::pin!(gateway.expire_idle_sessions_once("idle_expiry"));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            () = pause.entered.notified() => {}
            count = &mut expiry => panic!("expiry completed before its hook: {count}"),
        }
        let remaining_sessions = manager.session_count().await;
        let remaining = keys
            .iter()
            .any(|key| gateway_approval::approve(key, "user1") != Resolution::NothingPending);
        pause.resume.notify_one();
        tokio::select! {
            () = pause.entered.notified() => {}
            count = &mut expiry => panic!("expiry skipped its second hook: {count}"),
        }
        pause.resume.notify_one();
        assert_eq!(expiry.await, 2);
        for key in &keys {
            gateway_approval::clear(key);
        }
        assert!(
            !remaining,
            "one expired session kept its previous pending approval"
        );
        assert_eq!(remaining_sessions, 0);
    })
    .await
    .expect("expiry hooks failed to finish");
    if let Some(queue) = queue {
        queue.drain().await.unwrap();
    }
}

#[tokio::test]
async fn cancelled_or_unavailable_browser_retirement_preserves_the_gateway_session() {
    use hermes_tools::backends::browser::unavailable_browser_backend;
    use hermes_tools::session_browsers::{BrowserReleaseQueue, SessionBrowsers};

    let browsers = SessionBrowsers::new(|| unavailable_browser_backend("fixture browser"));
    let queue = BrowserReleaseQueue::start(browsers);
    let retirer = queue.retirer();
    let manager = Arc::new(SessionManager::new(SessionConfig {
        reset_policy: hermes_config::SessionResetPolicy::Idle { timeout_minutes: 0 },
        ..SessionConfig::default()
    }));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default())
        .with_browser_retirement(retirer.clone());
    let hooks_seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    for event in ["session:end", "on_session_finalize"] {
        hooks.register_in_process(
            event,
            Arc::new(RecordingHook {
                seen: hooks_seen.clone(),
            }),
        );
    }
    gateway.set_hook_registry(Arc::new(hooks)).await;
    let messages = Arc::new(Mutex::new(Vec::new()));
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: messages.clone(),
            }),
        )
        .await;
    gateway
        .set_message_handler(Arc::new(|_| {
            Box::pin(async { Ok("fixture response".into()) })
        }))
        .await;

    let first = test_incoming("open");
    gateway.route_message(&first).await.unwrap();
    let key = manager.compose_session_key(&first.platform, &first.chat_id, &first.user_id);
    let before = manager.get_session(&key).await.unwrap();
    let browser = retirer.lease(&key);
    let snapshot = browser.tool_overrides()["browser_snapshot"].clone();
    let fixture_error = snapshot.execute(serde_json::json!({})).await.unwrap_err();
    assert!(fixture_error.to_string().contains("fixture browser"));
    let mut slots = Vec::new();
    while let Some(slot) = retirer.try_reserve().unwrap() {
        slots.push(slot);
    }
    assert!(!slots.is_empty());

    let reset = test_incoming("/reset");
    {
        let mut pending = std::pin::pin!(gateway.route_message(&reset));
        assert!(futures::poll!(pending.as_mut()).is_pending());
        let mut other = test_incoming("/help");
        other.chat_id = "other".into();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            gateway.route_message(&other),
        )
        .await
        .expect("another chat waited for the full release queue")
        .unwrap();
        let other_key =
            manager.compose_session_key(&other.platform, &other.chat_id, &other.user_id);
        let other_browser = retirer.lease(&other_key);
        other.text = "/reset".into();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            gateway.route_message(&other),
        )
        .await
        .expect("a reset without a browser backend waited for release capacity")
        .unwrap();
        let stale = other_browser.tool_overrides()["browser_snapshot"]
            .execute(serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("browser was closed"));
    }
    let unchanged = manager.get_session(&key).await.unwrap();
    assert_eq!(unchanged.id, before.id);
    assert_eq!(unchanged.last_active_at, before.last_active_at);

    let mut racing = std::pin::pin!(gateway.route_message(&reset));
    assert!(futures::poll!(racing.as_mut()).is_pending());
    assert!(
        manager
            .replace_messages_and_title(&key, before.messages.clone(), Some("replacement".into()))
            .await
    );
    let switched = manager.get_session(&key).await.unwrap();
    drop(slots.pop());
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), racing)
        .await
        .expect("reset kept waiting after release capacity was restored")
        .unwrap_err();
    assert!(error.to_string().contains("Session changed before reset"));

    let sent_before_failure = messages.lock().unwrap().len();
    drop(slots);
    queue.drain().await.unwrap();

    let error = gateway.route_message(&reset).await.unwrap_err();
    assert!(error
        .to_string()
        .contains("Browser release worker has stopped"));
    assert_eq!(messages.lock().unwrap().len(), sent_before_failure);
    let after = manager.get_session(&key).await.unwrap();
    assert_eq!(after.id, before.id);
    assert_eq!(after.messages.len(), before.messages.len());
    assert_eq!(after.title.as_deref(), Some("replacement"));
    assert_eq!(after.last_active_at, switched.last_active_at);
    let error = snapshot.execute(serde_json::json!({})).await.unwrap_err();
    assert!(error.to_string().contains("fixture browser"));

    let mut dormant = test_incoming("/new");
    dormant.chat_id = "other".into();
    let dormant_key =
        manager.compose_session_key(&dormant.platform, &dormant.chat_id, &dormant.user_id);
    let dormant_before = manager.get_session(&dormant_key).await.unwrap();
    let dormant_error = gateway.route_message(&dormant).await.unwrap_err();
    assert!(dormant_error
        .to_string()
        .contains("Browser release worker has stopped"));
    let dormant_after = manager.get_session(&dormant_key).await.unwrap();
    assert_eq!(dormant_after.id, dormant_before.id);
    assert_eq!(dormant_after.last_active_at, dormant_before.last_active_at);

    let mut unknown = test_incoming("/clear");
    unknown.chat_id = "unknown".into();
    let unknown_key =
        manager.compose_session_key(&unknown.platform, &unknown.chat_id, &unknown.user_id);
    let unknown_error = gateway.route_message(&unknown).await.unwrap_err();
    assert!(unknown_error
        .to_string()
        .contains("Browser release worker has stopped"));
    assert!(manager.get_session(&unknown_key).await.is_none());
    assert_eq!(messages.lock().unwrap().len(), sent_before_failure);
    let events = hooks_seen.lock().unwrap();
    assert_eq!(
        events.len(),
        2,
        "an uncommitted reset announced finalisation: {events:?}"
    );
    assert!(events.iter().all(|(name, context)| {
        let key_field = if name == "session:end" {
            "session_id"
        } else {
            "session_key"
        };
        context[key_field] == "test:other"
    }));
}

#[derive(Default)]
struct PauseFirstPolicyFinalize {
    used: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl HookHandler for PauseFirstPolicyFinalize {
    async fn handle(&self, event: &HookEvent) -> Result<(), String> {
        if event.context["session_key"] == "test:shared"
            && event.context["reason"] == "auto_reset"
            && !self.used.swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        Ok(())
    }

    fn name(&self) -> &str {
        "pause-first-policy-finalize"
    }
}

#[tokio::test]
async fn delayed_policy_finalization_keeps_the_admitted_browser_generation() {
    use hermes_tools::backends::browser::unavailable_browser_backend;
    use hermes_tools::session_browsers::{BrowserReleaseQueue, SessionBrowsers};

    let browsers = SessionBrowsers::new(|| unavailable_browser_backend("fixture browser"));
    let queue = BrowserReleaseQueue::start(browsers.clone());
    let manager = Arc::new(SessionManager::new(SessionConfig {
        reset_policy: hermes_config::SessionResetPolicy::Idle { timeout_minutes: 0 },
        ..SessionConfig::default()
    }));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gateway = Gateway::new(manager.clone(), dm, GatewayConfig::default())
        .with_browser_retirement(queue.retirer());
    let pause = Arc::new(PauseFirstPolicyFinalize::default());
    let mut hooks = HookRegistry::new();
    hooks.register_in_process("on_session_finalize", pause.clone());
    gateway.set_hook_registry(Arc::new(hooks)).await;
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: Arc::default(),
            }),
        )
        .await;
    let (send, mut turns) = tokio::sync::mpsc::unbounded_channel();
    gateway
        .set_message_handler_with_context(Arc::new(move |_, context| {
            send.send(context.browser.unwrap()).unwrap();
            Box::pin(async { Ok("fixture response".into()) })
        }))
        .await;
    let message = |chat: &str, text: &str| IncomingMessage {
        platform: "test".into(),
        chat_id: chat.into(),
        user_id: "user1".into(),
        text: text.into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    gateway
        .route_message(&message("shared", "open"))
        .await
        .unwrap();
    let oldest = turns.try_recv().unwrap();
    let first_reset = message("shared", "first reset");
    let (first_result, (current, unrelated)) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(gateway.route_message(&first_reset), async {
                pause.entered.notified().await;
                gateway
                    .route_message(&message("shared", "second reset"))
                    .await
                    .unwrap();
                let current = turns.try_recv().unwrap();
                gateway
                    .route_message(&message("other", "open"))
                    .await
                    .unwrap();
                let unrelated = turns.try_recv().unwrap();
                pause.resume.notify_one();
                (current, unrelated)
            })
        })
        .await
        .expect("another route waited for the paused finalization hook");
    first_result.unwrap();
    assert!(turns.try_recv().is_err(), "a stale turn reached the model");
    let shared = manager.get_messages("test:shared").await;
    assert_eq!(shared.len(), 2);
    assert_eq!(shared[0].content, Message::user("second reset").content);
    let snapshot_error = |browser: BrowserLease| async move {
        browser.tool_overrides()["browser_snapshot"]
            .execute(serde_json::json!({}))
            .await
            .unwrap_err()
            .to_string()
    };
    let error = snapshot_error(oldest).await;
    assert!(error.contains("browser was closed"), "{error}");
    for browser in [current, unrelated] {
        let error = snapshot_error(browser).await;
        assert!(error.contains("fixture browser"), "{error}");
    }
    browsers.close_all().await;
    queue.drain().await.unwrap();
}

#[tokio::test]
async fn gateway_emits_agent_start_and_end_hooks() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process(
        "agent:*",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.set_hook_registry(Arc::new(hooks)).await;
    gw.register_adapter("test", adapter).await;
    gw.set_message_handler(Arc::new(|_messages| {
        Box::pin(async move { Ok("main-response".to_string()) })
    }))
    .await;

    let incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&incoming).await.is_ok());

    let events = hook_seen.lock().unwrap();
    let names: Vec<String> = events.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(
        names,
        vec!["agent:start".to_string(), "agent:end".to_string()]
    );
    let end_payload = events
        .iter()
        .find(|(name, _)| name == "agent:end")
        .map(|(_, ctx)| ctx.clone())
        .expect("agent:end payload should exist");
    assert_eq!(end_payload["success"], serde_json::json!(true));
}

#[tokio::test]
async fn gateway_busy_queue_mode_drains_fifo_followups() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let mut cfg = GatewayConfig::default();
    cfg.display.busy_input_mode = Some("queue".to_string());
    let gw = Arc::new(Gateway::new(session_mgr, dm_manager, cfg));
    gw.register_adapter("test", adapter).await;

    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let calls_for_handler = calls.clone();
    let entered_for_handler = entered_tx.clone();
    let release_for_handler = release_rx.clone();
    gw.set_message_handler(Arc::new(move |messages| {
        let calls = calls_for_handler.clone();
        let entered = entered_for_handler.clone();
        let release = release_for_handler.clone();
        Box::pin(async move {
            let latest = messages
                .iter()
                .rev()
                .find_map(|m| {
                    (m.role == MessageRole::User)
                        .then(|| m.content.clone())
                        .flatten()
                })
                .unwrap_or_default();
            calls.lock().unwrap().push(latest.clone());
            if latest == "first" {
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release.lock().await.take() {
                    let _ = rx.await;
                }
            }
            Ok(format!("reply:{latest}"))
        })
    }))
    .await;

    let gw_first = gw.clone();
    let first_task =
        tokio::spawn(async move { gw_first.route_message(&test_incoming("first")).await });
    entered_rx.await.expect("first route should enter handler");
    gw.route_message(&test_incoming("second"))
        .await
        .expect("second route should queue");
    release_tx.send(()).expect("release first route");
    first_task
        .await
        .expect("first task join")
        .expect("first route result");

    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["first".to_string(), "second".to_string()]
    );
    let texts: Vec<String> = sent
        .lock()
        .unwrap()
        .iter()
        .map(|(_, text)| text.clone())
        .collect();
    assert!(texts
        .iter()
        .any(|text| text.contains("Queued for the next turn")));
    assert!(texts.iter().any(|text| text == "reply:first"));
    assert!(texts.iter().any(|text| text == "reply:second"));
}

#[tokio::test]
async fn gateway_busy_queue_ack_can_be_suppressed() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let mut cfg = GatewayConfig::default();
    cfg.display.busy_input_mode = Some("queue".to_string());
    cfg.display.busy_ack_enabled = Some(false);
    let gw = Arc::new(Gateway::new(session_mgr, dm_manager, cfg));
    gw.register_adapter("test", adapter).await;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let entered_for_handler = entered_tx.clone();
    let release_for_handler = release_rx.clone();
    gw.set_message_handler(Arc::new(move |messages| {
        let entered = entered_for_handler.clone();
        let release = release_for_handler.clone();
        Box::pin(async move {
            let latest = messages
                .iter()
                .rev()
                .find_map(|m| {
                    (m.role == MessageRole::User)
                        .then(|| m.content.clone())
                        .flatten()
                })
                .unwrap_or_default();
            if latest == "first" {
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release.lock().await.take() {
                    let _ = rx.await;
                }
            }
            Ok(format!("reply:{latest}"))
        })
    }))
    .await;

    let gw_first = gw.clone();
    let first_task =
        tokio::spawn(async move { gw_first.route_message(&test_incoming("first")).await });
    entered_rx.await.expect("first route should enter handler");
    gw.route_message(&test_incoming("second"))
        .await
        .expect("second route should queue silently");
    assert!(
        sent.lock()
            .unwrap()
            .iter()
            .all(|(_, text)| !text.contains("Queued for the next turn")),
        "automatic busy ack should be suppressed"
    );
    release_tx.send(()).expect("release first route");
    first_task
        .await
        .expect("first task join")
        .expect("first route result");
}

#[tokio::test]
async fn gateway_queue_and_unattached_steering_bypass_busy_guard_and_drain() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let mut cfg = GatewayConfig::default();
    cfg.display.busy_input_mode = Some("interrupt".to_string());
    let gw = Arc::new(Gateway::new(session_mgr, dm_manager, cfg));
    gw.register_adapter("test", adapter).await;

    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let calls_for_handler = calls.clone();
    let entered_for_handler = entered_tx.clone();
    let release_for_handler = release_rx.clone();
    gw.set_message_handler(Arc::new(move |messages| {
        let calls = calls_for_handler.clone();
        let entered = entered_for_handler.clone();
        let release = release_for_handler.clone();
        Box::pin(async move {
            let latest = messages
                .iter()
                .rev()
                .find_map(|m| {
                    (m.role == MessageRole::User)
                        .then(|| m.content.clone())
                        .flatten()
                })
                .unwrap_or_default();
            calls.lock().unwrap().push(latest.clone());
            if latest == "first" {
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release.lock().await.take() {
                    let _ = rx.await;
                }
            }
            Ok(format!("reply:{latest}"))
        })
    }))
    .await;

    let first = test_incoming("first");
    let commands = async {
        entered_rx.await.expect("first route should enter handler");
        gw.route_message(&test_incoming("/queue second"))
            .await
            .expect("/queue should bypass and enqueue");
        gw.route_message(&test_incoming("/steer third"))
            .await
            .expect("/steer should enqueue without a live control");
        release_tx.send(()).expect("release first route");
    };
    let (first_result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(gw.route_message(&first), commands)
    })
    .await
    .expect("queue and steer should finish whilst the first turn is active");
    first_result.expect("first route result");

    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["first", "second", "third"]
    );
    let sent = sent.lock().unwrap();
    assert!(sent.iter().any(|(chat, text)| chat == "chat1"
        && text == "🧵 Queued follow-up for the active session: second"));
    assert!(sent.iter().any(|(chat, text)| chat == "chat1"
        && text == "🧵 No live steering hook was ready; queued follow-up: third"));
}

#[tokio::test]
async fn gateway_steer_and_stop_use_attached_busy_control() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Arc::new(Gateway::new(
        session_mgr,
        dm_manager,
        GatewayConfig::default(),
    ));
    gw.register_adapter("test", adapter).await;

    let control = Arc::new(BusyControlProbe::default());
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let control_for_handler = control.clone();
    let entered_for_handler = entered_tx.clone();
    let release_for_handler = release_rx.clone();
    gw.set_message_handler_with_context(Arc::new(move |_messages, ctx| {
        let control = control_for_handler.clone();
        let entered = entered_for_handler.clone();
        let release = release_for_handler.clone();
        Box::pin(async move {
            if let Some(registration) = ctx.busy_control {
                assert!(registration.attach(control).await);
            }
            if let Some(tx) = entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release.lock().await.take() {
                let _ = rx.await;
            }
            Ok("reply:first".to_string())
        })
    }))
    .await;

    let running = gw
        .background_tasks
        .submit("fetch timetable".into())
        .unwrap();
    let completed = gw.background_tasks.submit("read timetable".into()).unwrap();
    gw.background_tasks.complete(&completed, "9:15".into());

    let first = test_incoming("first");
    let commands = async {
        entered_rx.await.expect("first route should attach control");
        gw.route_message(&test_incoming("/steer check tests"))
            .await
            .expect("/steer should use attached control");
        gw.route_message(&test_incoming("/stop"))
            .await
            .expect("/stop should interrupt the active turn");
        release_tx.send(()).expect("release first route");
    };
    let (first_result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(gw.route_message(&first), commands)
    })
    .await
    .expect("steer and stop should finish whilst the first turn is active");
    first_result.expect("first route result");

    assert_eq!(
        gw.background_tasks.get_status(&running),
        Some(TaskStatus::Cancelled)
    );
    assert_eq!(
        gw.background_tasks.get_status(&completed),
        Some(TaskStatus::Completed)
    );
    assert_eq!(
        control.steers.lock().unwrap().as_slice(),
        ["check tests".to_string()]
    );
    assert_eq!(
        control.interrupts.lock().unwrap().as_slice(),
        ["User requested /stop for the active gateway task."]
    );
    let sent = sent.lock().unwrap();
    assert!(sent
        .iter()
        .any(|(chat, text)| chat == "chat1" && text == "🧭 Steered the running task: check tests"));
    assert!(sent
        .iter()
        .any(|(chat, text)| chat == "chat1" && text == "⏹ Agent stopped."));
}

#[tokio::test]
async fn gateway_hook_event_order_captures_start_status_step_end() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process(
        "agent:*",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Arc::new(Gateway::new(
        session_mgr,
        dm_manager,
        GatewayConfig::default(),
    ));
    gw.set_hook_registry(Arc::new(hooks)).await;
    gw.register_adapter("test", adapter).await;

    let gw_for_handler = gw.clone();
    gw.set_message_handler_with_context(Arc::new(move |_messages, ctx| {
        let gw = gw_for_handler.clone();
        Box::pin(async move {
            gw.emit_hook_event(
                "agent:status",
                serde_json::json!({
                    "platform": ctx.platform,
                    "user_id": ctx.user_id,
                    "session_id": ctx.session_key,
                    "event_type": "lifecycle",
                    "message": "Context pressure 85%"
                }),
            )
            .await;
            gw.emit_hook_event(
                "agent:step",
                serde_json::json!({
                    "platform": ctx.platform,
                    "user_id": ctx.user_id,
                    "session_id": ctx.session_key,
                    "iteration": 1,
                    "tool_names": ["memory"],
                    "tools": [{"name":"memory","result":"ok"}]
                }),
            )
            .await;
            Ok("done".to_string())
        })
    }))
    .await;

    let incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&incoming).await.is_ok());

    let events = hook_seen.lock().unwrap();
    let names: Vec<String> = events.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(
        names,
        vec![
            "agent:start".to_string(),
            "agent:status".to_string(),
            "agent:step".to_string(),
            "agent:end".to_string()
        ]
    );
}

#[tokio::test]
async fn gateway_emits_session_start_and_command_hook_events() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process(
        "session:*",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );
    hooks.register_in_process(
        "command:*",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.set_hook_registry(Arc::new(hooks)).await;
    gw.register_adapter("test", adapter).await;

    let incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/status".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&incoming).await.is_ok());

    let events = hook_seen.lock().unwrap();
    let names: Vec<String> = events.iter().map(|(name, _)| name.clone()).collect();
    assert!(names.contains(&"session:start".to_string()));
    assert!(names.contains(&"command:status".to_string()));
}

#[tokio::test]
async fn gateway_emits_session_end_and_reset_for_reset_command() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process(
        "session:*",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.set_hook_registry(Arc::new(hooks)).await;
    gw.register_adapter("test", adapter).await;
    gw.set_message_handler(Arc::new(|_messages| {
        Box::pin(async move { Ok("assistant".to_string()) })
    }))
    .await;
    let session_key = gw
        .session_manager
        .compose_session_key("test", "chat1", "user1");

    let normal = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&normal).await.is_ok());

    let reset = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/reset".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&reset).await.is_ok());

    let events = hook_seen.lock().unwrap();
    let names: Vec<String> = events.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(
        names,
        vec![
            "session:start".to_string(),
            "session:end".to_string(),
            "session:reset".to_string()
        ]
    );
    let end_payload = events
        .iter()
        .find(|(name, _)| name == "session:end")
        .map(|(_, ctx)| ctx.clone())
        .expect("session:end payload should exist");
    let reset_payload = events
        .iter()
        .find(|(name, _)| name == "session:reset")
        .map(|(_, ctx)| ctx.clone())
        .expect("session:reset payload should exist");
    assert_eq!(end_payload["session_id"], serde_json::json!(session_key));
    assert_eq!(reset_payload["session_id"], serde_json::json!(session_key));
}

#[tokio::test]
async fn gateway_emits_plugin_session_finalize_and_reset_for_reset_command() {
    check_explicit_reset_finalization(hermes_config::SessionResetPolicy::None).await;
}

#[tokio::test]
async fn explicit_reset_does_not_also_run_the_automatic_reset_policy() {
    check_explicit_reset_finalization(hermes_config::SessionResetPolicy::Idle {
        timeout_minutes: 0,
    })
    .await;
}

async fn check_explicit_reset_finalization(reset_policy: hermes_config::SessionResetPolicy) {
    struct ReadFinalizedSession {
        manager: Arc<SessionManager>,
        snapshots: Mutex<Vec<Session>>,
    }

    #[async_trait::async_trait]
    impl HookHandler for ReadFinalizedSession {
        async fn handle(&self, _event: &HookEvent) -> Result<(), String> {
            Err("finalisation did not supply a session snapshot".into())
        }

        async fn handle_finalized_session(
            &self,
            event: &HookEvent,
            snapshot: &Session,
        ) -> Result<(), String> {
            let key = event.context["session_key"].as_str().ok_or("missing key")?;
            let current = self
                .manager
                .get_session(key)
                .await
                .ok_or("missing session")?;
            assert_ne!(
                current.id, snapshot.id,
                "hook called before reset committed"
            );
            assert!(current.messages.is_empty());
            self.snapshots.lock().unwrap().push(snapshot.clone());
            Ok(())
        }

        fn name(&self) -> &str {
            "read-finalized-session"
        }
    }

    let session_mgr = Arc::new(SessionManager::new(SessionConfig {
        reset_policy,
        ..SessionConfig::default()
    }));
    let reader = Arc::new(ReadFinalizedSession {
        manager: session_mgr.clone(),
        snapshots: Mutex::default(),
    });
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process(
        "on_session_finalize",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );
    hooks.register_in_process("on_session_finalize", reader.clone());
    hooks.register_in_process(
        "on_session_reset",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );

    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.set_hook_registry(Arc::new(hooks)).await;
    gw.register_adapter("test", adapter).await;
    gw.set_message_handler(Arc::new(|_messages| {
        Box::pin(async move { Ok("assistant".to_string()) })
    }))
    .await;
    let session_key = gw
        .session_manager
        .compose_session_key("test", "chat-plugin-reset", "user1");

    let normal = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat-plugin-reset".into(),
        user_id: "user1".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&normal).await.is_ok());
    let old_session = gw
        .session_manager
        .get_session(&session_key)
        .await
        .expect("session should exist");
    assert!(!old_session.messages.is_empty());

    let reset = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat-plugin-reset".into(),
        user_id: "user1".into(),
        text: "/reset".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&reset).await.is_ok());

    let finalized = reader.snapshots.lock().unwrap();
    assert_eq!(finalized.len(), 1, "explicit reset finalised twice");
    assert_eq!(
        finalized[0].messages.len(),
        old_session.messages.len(),
        "finalisation lost the previous conversation"
    );
    assert_eq!(finalized[0].id, old_session.id);
    let events = hook_seen.lock().unwrap();
    let names: Vec<String> = events.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(
        names,
        vec![
            "on_session_finalize".to_string(),
            "on_session_reset".to_string()
        ]
    );
    let finalize_payload = &events[0].1;
    let reset_payload = &events[1].1;
    assert_eq!(
        finalize_payload["session_id"],
        serde_json::json!(old_session.id)
    );
    assert_eq!(
        finalize_payload["session_key"],
        serde_json::json!(session_key)
    );
    assert_eq!(finalize_payload["reason"], serde_json::json!("reset"));
    assert_eq!(finalize_payload.as_object().unwrap().len(), 6);
    assert_eq!(reset_payload["session_key"], serde_json::json!(session_key));
    assert_eq!(reset_payload["reason"], serde_json::json!("reset"));
    assert_ne!(reset_payload["session_id"], finalize_payload["session_id"]);
}

#[tokio::test]
async fn gateway_stop_all_finalizes_active_sessions() {
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process(
        "on_session_finalize",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let first = session_mgr
        .get_or_create_session("test", "stop-chat-a", "user1")
        .await;
    let second = session_mgr
        .get_or_create_session("test", "stop-chat-b", "user2")
        .await;
    let gw = Gateway::new(
        session_mgr,
        DmManager::with_pair_behavior(),
        GatewayConfig::default(),
    );
    gw.set_hook_registry(Arc::new(hooks)).await;

    gw.stop_all().await.expect("stop should succeed");

    let events = hook_seen.lock().unwrap();
    let session_ids: HashSet<String> = events
        .iter()
        .filter(|(name, _)| name == "on_session_finalize")
        .filter_map(|(_, ctx)| ctx["session_id"].as_str().map(ToOwned::to_owned))
        .collect();
    assert_eq!(
        session_ids,
        HashSet::from([first.id.clone(), second.id.clone()])
    );
    assert!(events
        .iter()
        .all(|(_, ctx)| ctx["reason"] == serde_json::json!("shutdown")));
}

#[tokio::test]
async fn gateway_idle_expiry_finalizes_removed_sessions() {
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process(
        "on_session_finalize",
        Arc::new(RecordingHook {
            seen: hook_seen.clone(),
        }),
    );

    let session_config = SessionConfig {
        reset_policy: hermes_config::session::SessionResetPolicy::Idle { timeout_minutes: 0 },
        ..SessionConfig::default()
    };
    let session_mgr = Arc::new(SessionManager::new(session_config));
    let expired = session_mgr
        .get_or_create_session("test", "idle-chat", "user1")
        .await;
    let session_key = session_mgr.compose_session_key("test", "idle-chat", "user1");
    let gw = Gateway::new(
        session_mgr.clone(),
        DmManager::with_pair_behavior(),
        GatewayConfig::default(),
    );
    gw.set_hook_registry(Arc::new(hooks)).await;

    let expired_count = gw.expire_idle_sessions_once("idle_expiry").await;

    assert_eq!(expired_count, 1);
    assert!(session_mgr.get_session(&session_key).await.is_none());
    let events = hook_seen.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "on_session_finalize");
    assert_eq!(events[0].1["session_id"], serde_json::json!(expired.id));
    assert_eq!(events[0].1["session_key"], serde_json::json!(session_key));
    assert_eq!(events[0].1["reason"], serde_json::json!("idle_expiry"));
}

#[tokio::test]
async fn gateway_idle_expiry_keeps_sessions_when_browser_worker_has_stopped() {
    use hermes_tools::backends::browser::unavailable_browser_backend;
    use hermes_tools::session_browsers::{BrowserReleaseQueue, SessionBrowsers};

    let sessions = Arc::new(SessionManager::new(SessionConfig {
        reset_policy: hermes_config::SessionResetPolicy::Idle { timeout_minutes: 0 },
        ..SessionConfig::default()
    }));
    let session = sessions
        .get_or_create_session("test", "idle-browser-chat", "user1")
        .await;
    let key = sessions.compose_session_key("test", "idle-browser-chat", "user1");
    assert!(session.should_reset());
    let queue = BrowserReleaseQueue::start(SessionBrowsers::new(|| {
        unavailable_browser_backend("fixture browser")
    }));
    let gateway = Gateway::new(
        sessions.clone(),
        DmManager::with_pair_behavior(),
        GatewayConfig::default(),
    )
    .with_browser_retirement(queue.retirer());
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.register_in_process(
        "on_session_finalize",
        Arc::new(RecordingHook {
            seen: events.clone(),
        }),
    );
    gateway.set_hook_registry(Arc::new(hooks)).await;
    queue.drain().await.unwrap();

    assert_eq!(gateway.expire_idle_sessions_once("idle_expiry").await, 0);
    assert_eq!(sessions.get_session(&key).await.unwrap().id, session.id);
    assert!(events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn gateway_hook_error_does_not_break_reset_command() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let mut hooks = HookRegistry::new();
    hooks.register_in_process("session:*", Arc::new(FailingHook));

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.set_hook_registry(Arc::new(hooks)).await;
    gw.register_adapter("test", adapter).await;

    let reset = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat-hook-error".into(),
        user_id: "user1".into(),
        text: "/new".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&reset).await.is_ok());

    let replies = sent.lock().unwrap();
    assert!(replies
        .iter()
        .any(|(_, text)| { text.contains("New conversation") || text.contains("Session reset") }));
}

struct EdgeAdapter {
    platform: &'static str,
    running: bool,
    messages: Arc<Mutex<Vec<(String, String)>>>,
}

#[async_trait]
impl PlatformAdapter for EdgeAdapter {
    fn platform_name(&self) -> &str {
        self.platform
    }
    fn is_running(&self) -> bool {
        self.running
    }
    async fn start(&self) -> Result<(), GatewayError> {
        Err(GatewayError::ConnectionFailed("start boom".into()))
    }
    async fn stop(&self) -> Result<(), GatewayError> {
        Err(GatewayError::ConnectionFailed("stop boom".into()))
    }
    async fn send_message(
        &self,
        chat_id: &str,
        text: &str,
        _parse_mode: Option<ParseMode>,
    ) -> Result<(), GatewayError> {
        self.messages
            .lock()
            .unwrap()
            .push((chat_id.to_string(), text.to_string()));
        Ok(())
    }
    async fn add_reaction(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _emoji: &str,
    ) -> Result<(), GatewayError> {
        Err(GatewayError::SendFailed("add failed".into()))
    }
    async fn edit_message(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn remove_reaction(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _emoji: &str,
    ) -> Result<(), GatewayError> {
        Err(GatewayError::SendFailed("remove failed".into()))
    }
    async fn send_file(
        &self,
        _chat_id: &str,
        _file_path: &str,
        _caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
}

fn telegram_incoming(
    chat_id: &str,
    user_id: &str,
    text: &str,
    message_id: Option<&str>,
    is_dm: bool,
) -> IncomingMessage {
    IncomingMessage {
        platform: "telegram".into(),
        chat_id: chat_id.into(),
        user_id: user_id.into(),
        text: text.into(),
        message_id: message_id.map(str::to_string),
        thread_id: None,
        is_dm,
    }
}

async fn gateway_with_test_adapter(
    session_cfg: SessionConfig,
    gw_cfg: GatewayConfig,
) -> (
    Gateway,
    Arc<SessionManager>,
    Arc<Mutex<Vec<(String, String)>>>,
) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let session_mgr = Arc::new(SessionManager::new(session_cfg));
    let mut dm = DmManager::with_ignore_behavior();
    dm.authorize_user("user1");
    let gw = Gateway::new(session_mgr.clone(), dm, gw_cfg);
    gw.register_adapter(
        "test",
        Arc::new(TestAdapter {
            messages: sent.clone(),
        }),
    )
    .await;
    (gw, session_mgr, sent)
}

#[tokio::test]
async fn gateway_core_helpers_lifecycle_policy_profile_and_recovery_edges() {
    let cfg: GatewayConfig = serde_json::from_str("{}").unwrap();
    assert!(cfg.kanban_dispatch_in_gateway);
    assert_eq!(role_label(MessageRole::System), "system");
    assert_eq!(role_label(MessageRole::Tool), "tool");

    let reg = BusyControlRegistration::new(
        "k1",
        Arc::new(RwLock::new(BusySessionCoordinator::default())),
    );
    assert!(format!("{reg:?}").contains("k1"));

    let mut dedup = MessageDeduplicator {
        seen: HashSet::new(),
        order: VecDeque::new(),
        capacity: 1,
    };
    assert!(!dedup.seen_or_record("a".into()));
    assert!(!dedup.seen_or_record("b".into()));
    let mut zero_dedup = MessageDeduplicator {
        seen: HashSet::new(),
        order: VecDeque::new(),
        capacity: 0,
    };
    assert!(!zero_dedup.seen_or_record("z".into()));

    let mut policy = PlatformAccessPolicy::default();
    policy.allowed_users.insert("   ".into());
    assert!(!policy.is_user_allowed("   "));
    assert!(!policy.is_user_allowed("alice"));
    assert!(!policy.is_group_chat_authorized("   "));

    let aliases = BTreeMap::new();
    assert!(resolve_gateway_profile_name("  ", &aliases).is_err());
    assert!(resolve_gateway_profile_name("a/b", &aliases).is_err());
    assert!(resolve_gateway_profile_name("bad name!", &aliases).is_err());
    let tmp = tempfile::tempdir().unwrap();
    let profiles_dir = tmp.path().join("profiles");
    std::fs::create_dir_all(&profiles_dir).unwrap();
    std::fs::write(profiles_dir.join("seq.yaml"), "- one\n- two\n").unwrap();
    {
        let _home = HermesHomeEnvGuard::set(tmp.path());
        assert!(load_gateway_profile_overlay("seq").is_err());
    }
    let meta_reply = render_profile_overlay_reply(
        "bare",
        &GatewayProfileOverlay {
            name: "bare".into(),
            path: profiles_dir.join("bare.yaml"),
            model: None,
            provider: None,
            personality: None,
            home: None,
        },
    );
    assert!(meta_reply.contains("metadata only"));

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm, GatewayConfig::default());
    assert_eq!(
        gw.recover_pending_replies_with_retries(std::time::Duration::from_millis(1))
            .await,
        0
    );
    gw.enable_reply_recovery(tmp.path(), |_| false);
    gw.enable_reply_recovery(tmp.path(), |_| false);
    assert!(gw.reply_begin_send(None, "reply").await.is_err());

    let mut pass = RecoverPassOutcome::default();
    assert!(!should_send_after_attempt(
        crate::reply_recovery::AttemptOutcome::Missing,
        "s",
        &mut pass
    ));
    assert!(!should_send_after_attempt(
        crate::reply_recovery::AttemptOutcome::WriteFailed,
        "s",
        &mut pass
    ));
    assert!(pass.write_failed);

    let events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    let hook = Arc::new(RecordingHook {
        seen: events.clone(),
    });
    hooks.register_in_process("on_session_finalize", hook);
    gw.set_hook_registry(Arc::new(hooks)).await;
    gw.emit_session_finalize(
        "k",
        Arc::new(Session::new(
            "test",
            "k",
            "user1",
            hermes_config::session::SessionType::Dm,
            hermes_config::SessionResetPolicy::default(),
        )),
        "manual",
    )
    .await;
    assert_eq!(events.lock().unwrap().len(), 1);
    Gateway::run_admission_lifecycle(
        &HookRegistry::new(),
        &test_incoming("hi"),
        "k",
        SessionTransition::Existing,
    )
    .await;

    gw.register_adapter(
        "fail",
        Arc::new(EdgeAdapter {
            platform: "fail",
            running: false,
            messages: Arc::default(),
        }),
    )
    .await;
    assert!(gw.start_all().await.is_err());
    assert!(gw.stop_all().await.is_ok());
}

#[tokio::test]
async fn routing_methods_policies_reactions_drain_cap_and_quick_aliases() {
    let mut quick = BTreeMap::new();
    for (k, target) in [
        ("q_reply", "/background"),
        ("q_help", "/help"),
        ("q_unknown", "/nonexistent_cmd_xyz"),
        ("q_yolo", "/yolo"),
        ("q_ver", "/version"),
        ("q_pers", "/personality pirate"),
    ] {
        quick.insert(
            k.to_string(),
            hermes_config::QuickCommandConfig {
                kind: "alias".into(),
                target: Some(target.into()),
                ..Default::default()
            },
        );
    }

    let sent = Arc::new(Mutex::new(Vec::new()));
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gw = Gateway::new(
        session_mgr.clone(),
        dm,
        GatewayConfig {
            quick_commands: quick,
            ..GatewayConfig::default()
        },
    );
    gw.register_adapter(
        "telegram",
        Arc::new(EdgeAdapter {
            platform: "telegram",
            running: true,
            messages: sent.clone(),
        }),
    )
    .await;
    gw.set_message_handler(Arc::new(|_| Box::pin(async { Ok("ok".into()) })))
        .await;

    let pair_dm = telegram_incoming("c-pair", "stranger", "hi", None, true);
    gw.route_message(&pair_dm).await.unwrap();
    assert!(sent
        .lock()
        .unwrap()
        .iter()
        .any(|(_, t)| t.contains("pairing code")));

    let mut policies = HashMap::new();
    policies.insert(
        "telegram".into(),
        PlatformAccessPolicy {
            group_mode: GroupAccessMode::Disabled,
            ..Default::default()
        },
    );
    let discord_policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        ..Default::default()
    };
    policies.insert("discord".into(), discord_policy.clone());
    gw.set_platform_access_policies(policies).await;
    let disabled_group = telegram_incoming("-1001", "user1", "hello", Some("m1"), false);
    gw.route_message(&disabled_group).await.unwrap();
    gw.warn_fail_closed_default_once("discord", &discord_policy)
        .await;

    let react_dm = telegram_incoming("c-react", "user1", "react test", Some("m2"), true);
    gw.route_message(&react_dm).await.unwrap();

    for cmd in [
        "/q_reply",
        "/q_help",
        "/q_unknown",
        "/q_yolo",
        "/q_ver",
        "/q_pers",
    ] {
        assert!(gw.resolve_quick_command(cmd).await.unwrap().is_some());
    }

    let (gw_drain, _, _) =
        gateway_with_test_adapter(SessionConfig::default(), GatewayConfig::default()).await;
    let gw_drain = Arc::new(gw_drain);
    let gw_ref = gw_drain.clone();
    let enqueued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let enq_ref = enqueued.clone();
    gw_drain
        .set_message_handler(Arc::new(move |_| {
            let gw_ref = gw_ref.clone();
            let enq_ref = enq_ref.clone();
            Box::pin(async move {
                if enq_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 33 {
                    let mut busy = gw_ref.busy_sessions.write().await;
                    busy.handle_busy_message(
                        "test:chat1",
                        Gateway::incoming_to_busy_event(&test_incoming("next"), "next"),
                        crate::session_control::BusyInputMode::Queue,
                    );
                }
                Ok("step".into())
            })
        }))
        .await;
    gw_drain
        .route_message(&test_incoming("start"))
        .await
        .unwrap();
    assert_eq!(enqueued.load(std::sync::atomic::Ordering::SeqCst), 34);
}

#[tokio::test]
async fn routing_send_streaming_compression_background_expiry_and_utf8_edges() {
    let display = hermes_config::DisplayConfig {
        busy_ack_enabled: Some(false),
        ..Default::default()
    };
    let (gw, session_mgr, _sent) = gateway_with_test_adapter(
        SessionConfig {
            reset_policy: hermes_config::SessionResetPolicy::Idle { timeout_minutes: 0 },
            ..SessionConfig::default()
        },
        GatewayConfig {
            streaming_enabled: true,
            display,
            ..GatewayConfig::default()
        },
    )
    .await;

    let err = gw
        .route_message(&test_incoming("no stream"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("No streaming handler"));

    gw.set_streaming_handler(Arc::new(|_, on_chunk| {
        Box::pin(async move {
            on_chunk("partial".into());
            tokio::task::yield_now().await;
            Ok("   ".into())
        })
    }))
    .await;
    gw.route_message(&test_incoming("stream empty"))
        .await
        .unwrap();

    let poisoned = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = poisoned.lock().unwrap();
        panic!("poison");
    }));
    gw.flush_post_delivery_messages(
        "test",
        "chat1",
        None,
        poisoned,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .await;

    assert!(gw
        .build_status_text("test:chat1")
        .await
        .contains("busy ack: OFF"));

    let mut blank_id = test_incoming("x");
    blank_id.message_id = Some("   ".into());
    assert!(Gateway::dedup_key(&blank_id).is_none());

    let admitted = session_mgr
        .admit_session("test", "comp", "user1", None)
        .await
        .unwrap();
    let comp_key = session_mgr.compose_session_key("test", "comp", "user1");
    session_mgr
        .replace_messages(
            &comp_key,
            vec![
                Message::system("sys"),
                Message::user("u1"),
                Message::assistant("a1"),
                Message::user("u2"),
            ],
        )
        .await;
    let outcome = gw
        .compress_context(&comp_key, &admitted.generation, 2)
        .await;
    assert!(matches!(
        outcome,
        Some(CompressionOutcome::Compressed { .. })
    ));

    let stale_gen = SessionGeneration::default();
    gw.set_message_handler_with_context(Arc::new(|_, _| Box::pin(async { Ok("btw-ans".into()) })))
        .await;
    for (btw, gen) in [
        (true, &stale_gen),
        (true, &admitted.generation),
        (false, &admitted.generation),
    ] {
        assert!(gw
            .handle_background_command(&test_incoming("q"), &comp_key, "q", btw, None, gen)
            .await
            .unwrap());
    }
    gw.set_message_handler_with_context(Arc::new(|_, _| {
        Box::pin(async { Err(GatewayError::Platform("fail".into())) })
    }))
    .await;
    assert!(gw
        .handle_background_command(
            &test_incoming("q"),
            &comp_key,
            "q",
            false,
            None,
            &admitted.generation,
        )
        .await
        .unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    assert!(gw.expire_idle_sessions_once("idle").await >= 1);
    let _ = session_mgr
        .admit_session("test", "watch", "user1", None)
        .await
        .unwrap();
    let gw_arc = Arc::new(gw);
    let watcher_gw = gw_arc.clone();
    let handle = tokio::spawn(async move {
        watcher_gw.session_expiry_watcher(1).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    handle.abort();

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let _home = HermesHomeEnvGuard::set(tmp.path());
        let media_dir = tmp.path().join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let target = media_dir.join(std::ffi::OsStr::from_bytes(b"bad-\xff.txt"));
        std::fs::write(&target, b"ok").unwrap();
        let alias = media_dir.join("alias.txt");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let alias_str = alias.to_str().unwrap();
        assert!(gw_arc
            .send_file("test", "chat1", alias_str, None)
            .await
            .is_err());
        gw_arc
            .send_message("test", "chat1", &format!("MEDIA:{alias_str}"), None)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn slash_command_methods_remaining_arms_and_helpers() {
    let (gw, session_mgr, _sent) =
        gateway_with_test_adapter(SessionConfig::default(), GatewayConfig::default()).await;

    assert_eq!(gw.default_tool_progress_for_platform("telegram"), "off");
    assert_eq!(gw.default_tool_progress_for_platform("discord"), "all");

    let inc = test_incoming("/unknown_cmd_xyz");
    let admitted = session_mgr
        .admit_session(&inc.platform, &inc.chat_id, &inc.user_id, None)
        .await
        .unwrap();
    let key = session_mgr.compose_session_key(&inc.platform, &inc.chat_id, &inc.user_id);

    let out = gw
        .execute_slash_command(
            &inc,
            &key,
            "/unknown_cmd_xyz",
            GatewayCommandResult::Unknown("nope".into()),
            None,
            Some(admitted.generation.clone()),
        )
        .await
        .unwrap();
    assert!(matches!(out, SlashCommandOutcome::Handled));

    assert!(gw
        .execute_slash_command(
            &inc,
            &key,
            "/btw hi",
            GatewayCommandResult::BtwTask {
                prompt: "hi".into(),
            },
            None,
            Some(admitted.generation.clone()),
        )
        .await
        .is_err());

    gw.apply_model_switch_command(
        &inc,
        &key,
        ModelSwitchRequest {
            model: "gpt-5".into(),
            provider: None,
            scope: ModelSwitchScope::Global,
            force_refresh: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        gw.effective_session_model(&key).await.as_deref(),
        Some("gpt-5")
    );

    assert!(!gw
        .apply_command_result(
            &inc,
            &key,
            GatewayCommandResult::ForwardPrompt { prompt: "p".into() },
            None,
            None,
        )
        .await
        .unwrap());
    assert!(!gw
        .apply_command_result(
            &inc,
            &key,
            GatewayCommandResult::ResolveCommandApproval {
                choice: hermes_tools::approval::ApprovalChoice::Once,
                resolve_all: false,
            },
            None,
            None,
        )
        .await
        .unwrap());
    for cmd in [
        GatewayCommandResult::CompressContext("c".into()),
        GatewayCommandResult::SetTitle {
            title: "t".into(),
            reply: "r".into(),
        },
        GatewayCommandResult::Rollback { steps: 1 },
        GatewayCommandResult::Undo,
        GatewayCommandResult::Noop,
        GatewayCommandResult::SwitchSession {
            session_id: "missing-session-id".into(),
        },
    ] {
        assert!(gw
            .apply_command_result(&inc, &key, cmd, None, None)
            .await
            .unwrap());
    }

    for (title, reply) in [("  Trimmed  ", "ok"), ("   ", "ok")] {
        assert!(gw
            .apply_command_result(
                &inc,
                &key,
                GatewayCommandResult::SetTitle {
                    title: title.into(),
                    reply: reply.into(),
                },
                None,
                Some(admitted.generation.clone()),
            )
            .await
            .unwrap());
    }

    let _ = session_mgr
        .admit_session("test", "other-chat", "user1", None)
        .await
        .unwrap();
    let other_key = session_mgr.compose_session_key("test", "other-chat", "user1");
    let other_id = session_mgr.get_session(&other_key).await.unwrap().id;
    assert!(gw
        .apply_command_result(
            &inc,
            &key,
            GatewayCommandResult::SwitchSession {
                session_id: other_id,
            },
            None,
            Some(SessionGeneration::default()),
        )
        .await
        .unwrap());
}
