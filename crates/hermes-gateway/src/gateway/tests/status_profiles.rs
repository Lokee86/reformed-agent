struct ThreadRenameAdapter {
    messages: Arc<Mutex<Vec<(String, String)>>>,
    renames: Arc<Mutex<Vec<(String, String)>>>,
    rename_error: Option<&'static str>,
}

#[async_trait::async_trait]
impl PlatformAdapter for ThreadRenameAdapter {
    async fn start(&self) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn stop(&self) -> Result<(), GatewayError> {
        Ok(())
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

    async fn edit_message(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn send_file(
        &self,
        _chat_id: &str,
        _file_path: &str,
        _caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn rename_thread(&self, thread_id: &str, title: &str) -> Result<bool, GatewayError> {
        self.renames
            .lock()
            .unwrap()
            .push((thread_id.to_string(), title.to_string()));
        match self.rename_error {
            Some(error) => Err(GatewayError::Platform(error.into())),
            None => Ok(true),
        }
    }

    fn is_running(&self) -> bool {
        true
    }

    fn platform_name(&self) -> &str {
        "discord"
    }
}

#[tokio::test]
async fn gateway_status_updates_use_platform_status_api() {
    let updates = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(StatusUpdateAdapter {
        updates: updates.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let gw = Gateway::with_defaults(session_mgr, GatewayConfig::default());
    gw.register_adapter("status-test", adapter).await;

    gw.send_or_update_status(
        "status-test",
        "chat1",
        "context_pressure",
        "compressing",
        None,
    )
    .await
    .expect("first status update should succeed");
    gw.send_or_update_status("status-test", "chat1", "context_pressure", "done", None)
        .await
        .expect("second status update should succeed");

    let updates = updates.lock().unwrap();
    assert_eq!(
        *updates,
        vec![
            (
                "chat1".to_string(),
                "context_pressure".to_string(),
                "compressing".to_string()
            ),
            (
                "chat1".to_string(),
                "context_pressure".to_string(),
                "done".to_string()
            )
        ]
    );
}

#[tokio::test]
async fn gateway_edits_native_messages_and_reports_missing_delivery_adapters() {
    let updates = Arc::new(Mutex::new(Vec::new()));
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let gw = Gateway::with_defaults(session_mgr, GatewayConfig::default());
    gw.register_adapter(
        "status-test",
        Arc::new(StatusUpdateAdapter {
            updates: updates.clone(),
        }),
    )
    .await;

    gw.edit_message("status-test", "chat1", "message-42", "revised text")
        .await
        .expect("native edit should reach the adapter");
    let errors = [
        gw.edit_message("unknown", "chat1", "message-42", "revised text")
            .await,
        gw.send_or_update_status("unknown", "chat1", "progress", "working", None)
            .await,
        gw.send_file("unknown", "chat1", "report.pdf", None).await,
    ];
    for result in errors {
        assert!(matches!(
            result,
            Err(GatewayError::Platform(message))
                if message == "No adapter registered for platform: unknown"
        ));
    }
    assert_eq!(
        updates.lock().unwrap().as_slice(),
        &[(
            String::from("chat1"),
            String::from("message-42"),
            String::from("revised text"),
        )],
    );
}

#[tokio::test]
async fn gateway_route_dm_denied() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());

    let incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "unknown_user".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };

    assert!(!gw.is_user_authorized(&incoming.user_id, &incoming.platform).await);
    // Should succeed (deny silently)
    let result = gw.route_message(&incoming).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn gateway_route_no_handler() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());

    let incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };

    assert!(gw.is_user_authorized(&incoming.user_id, &incoming.platform).await);
    // Should fail because no message handler is set
    let result = gw.route_message(&incoming).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn gateway_route_group_message_skips_dm_check() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());

    let incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "-group1".into(),
        user_id: "unknown_user".into(),
        text: "hello group".into(),
        message_id: None,
        thread_id: None,
        is_dm: false, // Group message, no DM check
    };

    // Should fail because no handler, but DM check is skipped
    let result = gw.route_message(&incoming).await;
    assert!(result.is_err()); // No handler configured
}

#[tokio::test]
async fn gateway_group_allowlist_denies_unauthorized_user() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_users.insert("allowed_user".to_string());
    policies.insert("telegram".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let incoming = IncomingMessage {
        platform: "telegram".into(),
        chat_id: "-100123".into(),
        user_id: "other_user".into(),
        text: "hello group".into(),
        message_id: None,
        thread_id: None,
        is_dm: false,
    };

    let result = gw.route_message(&incoming).await;
    assert!(result.is_ok());
    assert_eq!(
        gw.session_transcript_len("telegram", "-100123", "other_user")
            .await,
        0
    );
}

#[tokio::test]
async fn gateway_discord_group_allowlist_honors_authorized_source_pairing() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_ignore_behavior();
    dm_manager.authorize_user_for_platform("discord", "paired_user");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    assert!(gw.is_user_authorized("paired_user", "discord").await);
    assert!(!gw.is_user_authorized("paired_user", "telegram").await);
    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_users.insert("allowed_user".to_string());
    policies.insert("discord".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let incoming = IncomingMessage {
        platform: "discord".into(),
        chat_id: "guild:42".into(),
        user_id: "paired_user".into(),
        text: "hello group".into(),
        message_id: Some("m1".into()),
        thread_id: None,
        is_dm: false,
    };

    assert!(gw.route_message(&incoming).await.is_err());
    assert_eq!(
        gw.session_transcript_len("discord", "guild:42", "paired_user")
            .await,
        1
    );
}

#[tokio::test]
async fn gateway_group_allowlist_star_authorizes_any_sender() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_users.insert("*".to_string());
    policies.insert("telegram".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let incoming = IncomingMessage {
        platform: "telegram".into(),
        chat_id: "-100123".into(),
        user_id: "any_user".into(),
        text: "hello group".into(),
        message_id: None,
        thread_id: None,
        is_dm: false,
    };

    let result = gw.route_message(&incoming).await;
    assert!(result.is_err());
    assert_eq!(
        gw.session_transcript_len("telegram", "-100123", "any_user")
            .await,
        1
    );
}

#[test]
fn discord_fail_closed_default_warning_is_precise() {
    let fail_closed = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        ..PlatformAccessPolicy::default()
    };
    let message = fail_closed
        .fail_closed_default_warning("discord")
        .expect("discord allowlist mode without grants should warn");
    assert!(message.contains("Discord messages are being denied"));
    assert!(message.contains("DISCORD_ALLOW_ALL_USERS=true"));

    let with_user = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        allowed_users: ["allowed_user"].into_iter().map(String::from).collect(),
        ..PlatformAccessPolicy::default()
    };
    assert!(with_user.fail_closed_default_warning("discord").is_none());

    let open_mode = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Open,
        ..PlatformAccessPolicy::default()
    };
    assert!(open_mode.fail_closed_default_warning("discord").is_none());
    assert!(fail_closed.fail_closed_default_warning("telegram").is_none());
}

#[tokio::test]
async fn gateway_group_chat_authorization_allows_listed_chat_sender() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_users.insert("999".to_string());
    policy
        .authorized_group_chats
        .insert("-1001878443972".to_string());
    policies.insert("telegram".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let legacy_chat_source = IncomingMessage {
        platform: "telegram".into(),
        chat_id: "-1001878443972".into(),
        user_id: "123".into(),
        text: "hello group".into(),
        message_id: None,
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&legacy_chat_source).await.is_err());
    assert_eq!(
        gw.session_transcript_len("telegram", "-1001878443972", "123")
            .await,
        1
    );

    let sender_source = IncomingMessage {
        platform: "telegram".into(),
        chat_id: "-1009999999999".into(),
        user_id: "999".into(),
        text: "hello group".into(),
        message_id: None,
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&sender_source).await.is_err());
    assert_eq!(
        gw.session_transcript_len("telegram", "-1009999999999", "999")
            .await,
        1
    );
}

#[tokio::test]
async fn gateway_route_unauthorized_dm_pairs_with_code_message() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_pair_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("whatsapp", adapter).await;

    let incoming = IncomingMessage {
        platform: "whatsapp".into(),
        chat_id: "15551234567@s.whatsapp.net".into(),
        user_id: "15551234567@s.whatsapp.net".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };

    assert!(gw.route_message(&incoming).await.is_ok());
    {
        let messages = sent.lock().unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].1.contains("pairing code"));
    }
    assert_eq!(
        gw.session_transcript_len(
            "whatsapp",
            "15551234567@s.whatsapp.net",
            "15551234567@s.whatsapp.net"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn gateway_route_rate_limited_dm_sends_no_response() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_pair_behavior();
    dm_manager.record_pairing_rate_limit("whatsapp", "15551234567@s.whatsapp.net");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("whatsapp", adapter).await;

    let incoming = IncomingMessage {
        platform: "whatsapp".into(),
        chat_id: "15551234567@s.whatsapp.net".into(),
        user_id: "15551234567@s.whatsapp.net".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };

    assert!(gw.route_message(&incoming).await.is_ok());
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(
        gw.session_transcript_len(
            "whatsapp",
            "15551234567@s.whatsapp.net",
            "15551234567@s.whatsapp.net"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn gateway_channel_allow_and_ignore_policy_matches_discord_contract() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("discord", adapter).await;
    gw.set_message_handler(Arc::new(|_messages| {
        Box::pin(async { Ok("handled".to_string()) })
    }))
    .await;

    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Open,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_channels.insert("allowed".to_string());
    policy.ignored_channels.insert("ignored".to_string());
    policies.insert("discord".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let ignored = IncomingMessage {
        platform: "discord".into(),
        chat_id: "ignored".into(),
        user_id: "user1".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&ignored).await.is_ok());
    assert_eq!(
        gw.session_transcript_len("discord", "ignored", "user1")
            .await,
        0
    );

    let not_allowed = IncomingMessage {
        platform: "discord".into(),
        chat_id: "other".into(),
        user_id: "user1".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&not_allowed).await.is_ok());
    assert_eq!(
        gw.session_transcript_len("discord", "other", "user1").await,
        0
    );

    let allowed = IncomingMessage {
        platform: "discord".into(),
        chat_id: "allowed".into(),
        user_id: "user1".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&allowed).await.is_ok());
    assert_eq!(
        gw.session_transcript_len("discord", "allowed", "user1")
            .await,
        2
    );
    assert_eq!(sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gateway_allowed_channel_policy_blocks_mentions_but_not_dms() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_ignore_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("telegram", adapter).await;
    gw.set_message_handler(Arc::new(|_messages| {
        Box::pin(async { Ok("handled".to_string()) })
    }))
    .await;

    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Open,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_channels.insert("-100allowed".to_string());
    policies.insert("telegram".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let mentioned_blocked_group = IncomingMessage {
        platform: "telegram".into(),
        chat_id: "-100blocked".into(),
        user_id: "user1".into(),
        text: "@hermes_bot hello".into(),
        message_id: Some("m1".into()),
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&mentioned_blocked_group).await.is_ok());
    assert_eq!(
        gw.session_transcript_len("telegram", "-100blocked", "user1")
            .await,
        0
    );

    let dm = IncomingMessage {
        platform: "telegram".into(),
        chat_id: "-100blocked".into(),
        user_id: "user1".into(),
        text: "dm hello".into(),
        message_id: Some("m2".into()),
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&dm).await.is_ok());
    assert_eq!(
        gw.session_transcript_len("telegram", "-100blocked", "user1")
            .await,
        2
    );
}

#[tokio::test]
async fn gateway_discord_slash_requires_allowlist() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_ignore_behavior();
    dm_manager.authorize_user_for_platform("discord", "paired_user");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("discord", adapter).await;

    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Open,
        slash_requires_allowlist: true,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_users.insert("allowed_user".to_string());
    policies.insert("discord".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let denied = IncomingMessage {
        platform: "discord".into(),
        chat_id: "guild:1".into(),
        user_id: "random_user".into(),
        text: "/status".into(),
        message_id: Some("m1".into()),
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&denied).await.is_ok());
    assert_eq!(
        gw.session_transcript_len("discord", "guild:1", "random_user")
            .await,
        0
    );

    let allowed = IncomingMessage {
        platform: "discord".into(),
        chat_id: "guild:1".into(),
        user_id: "allowed_user".into(),
        text: "/status".into(),
        message_id: Some("m2".into()),
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&allowed).await.is_ok());
    {
        let sent_msgs = sent.lock().unwrap();
        assert_eq!(sent_msgs.len(), 1);
        assert_eq!(sent_msgs[0].0, "guild:1");
        assert!(!sent_msgs[0].1.trim().is_empty());
    }

    let paired = IncomingMessage {
        platform: "discord".into(),
        chat_id: "guild:1".into(),
        user_id: "paired_user".into(),
        text: "/status".into(),
        message_id: Some("m3".into()),
        thread_id: None,
        is_dm: false,
    };
    assert!(gw.route_message(&paired).await.is_ok());
    let sent_msgs = sent.lock().unwrap();
    assert_eq!(sent_msgs.len(), 2);
    assert_eq!(sent_msgs[1].0, "guild:1");
    assert!(!sent_msgs[1].1.trim().is_empty());
}

#[tokio::test]
async fn gateway_discord_bot_sender_can_bypass_user_allowlist_when_enabled() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        bot_sender_bypasses_allowlist: true,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_users.insert("human_user".to_string());
    policies.insert("discord".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let incoming = IncomingMessage {
        platform: "discord".into(),
        chat_id: "guild:1".into(),
        user_id: "worker_bot".into(),
        text: "notion event".into(),
        message_id: Some("m1".into()),
        thread_id: None,
        is_dm: false,
    };

    assert!(gw
        .route_message_from_sender(&incoming, IncomingSender::bot())
        .await
        .is_err());
    assert_eq!(
        gw.session_transcript_len("discord", "guild:1", "worker_bot")
            .await,
        1
    );
}

#[tokio::test]
async fn gateway_discord_bot_sender_still_rejected_when_bypass_disabled() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    let mut policies = HashMap::new();
    let mut policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        bot_sender_bypasses_allowlist: false,
        ..PlatformAccessPolicy::default()
    };
    policy.allowed_users.insert("human_user".to_string());
    policies.insert("discord".to_string(), policy);
    gw.set_platform_access_policies(policies).await;

    let incoming = IncomingMessage {
        platform: "discord".into(),
        chat_id: "guild:1".into(),
        user_id: "worker_bot".into(),
        text: "notion event".into(),
        message_id: Some("m1".into()),
        thread_id: None,
        is_dm: false,
    };

    assert!(gw
        .route_message_from_sender(&incoming, IncomingSender::bot())
        .await
        .is_ok());
    assert_eq!(
        gw.session_transcript_len("discord", "guild:1", "worker_bot")
            .await,
        0
    );
}

#[tokio::test]
async fn gateway_discord_bot_bypass_does_not_apply_to_humans_or_other_platforms() {
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_ignore_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    let mut policies = HashMap::new();
    let mut discord_policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        bot_sender_bypasses_allowlist: true,
        ..PlatformAccessPolicy::default()
    };
    discord_policy
        .allowed_users
        .insert("human_user".to_string());
    policies.insert("discord".to_string(), discord_policy);
    let mut telegram_policy = PlatformAccessPolicy {
        group_mode: GroupAccessMode::Allowlist,
        bot_sender_bypasses_allowlist: true,
        ..PlatformAccessPolicy::default()
    };
    telegram_policy
        .allowed_users
        .insert("human_user".to_string());
    policies.insert("telegram".to_string(), telegram_policy);
    gw.set_platform_access_policies(policies).await;

    let discord_human = IncomingMessage {
        platform: "discord".into(),
        chat_id: "guild:1".into(),
        user_id: "other_human".into(),
        text: "hello".into(),
        message_id: Some("m1".into()),
        thread_id: None,
        is_dm: false,
    };
    assert!(gw
        .route_message_from_sender(&discord_human, IncomingSender::human())
        .await
        .is_ok());
    assert_eq!(
        gw.session_transcript_len("discord", "guild:1", "other_human")
            .await,
        0
    );

    let telegram_bot = IncomingMessage {
        platform: "telegram".into(),
        chat_id: "-100123".into(),
        user_id: "worker_bot".into(),
        text: "hello".into(),
        message_id: Some("m2".into()),
        thread_id: None,
        is_dm: false,
    };
    assert!(gw
        .route_message_from_sender(&telegram_bot, IncomingSender::bot())
        .await
        .is_ok());
    assert_eq!(
        gw.session_transcript_len("telegram", "-100123", "worker_bot")
            .await,
        0
    );
}

#[tokio::test]
async fn gateway_executes_status_command_without_agent_handler() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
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

    let result = gw.route_message(&incoming).await;
    assert!(result.is_ok());

    let msgs = sent.lock().unwrap();
    assert!(msgs.iter().any(|(_, text)| text.contains("Gateway status")));
}

#[tokio::test]
async fn gateway_compress_command_appends_warning_when_summary_unavailable() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;

    let session_key = gw
        .session_manager
        .compose_session_key("test", "chat1", "user1");
    let _ = gw
        .session_manager
        .get_or_create_session("test", "chat1", "user1")
        .await;
    gw.session_manager
        .add_message(&session_key, Message::system("sys"))
        .await;
    for _ in 0..40 {
        gw.session_manager
            .add_message(
                &session_key,
                Message {
                    role: MessageRole::Tool,
                    content: None,
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                    anthropic_content_blocks: None,
                    cache_control: None,
                },
            )
            .await;
    }

    let incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/compress".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };

    assert!(gw.route_message(&incoming).await.is_ok());

    let msgs = sent.lock().unwrap();
    let reply = msgs.last().map(|(_, t)| t.clone()).unwrap_or_default();
    assert!(reply.contains("Context compressed"));
    assert!(reply.contains("⚠️ Context compression summary failed"));
    assert!(reply.contains("historical message(s) were removed"));
}

#[tokio::test]
async fn gateway_compress_command_emits_summary_without_warning() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;

    let session_key = gw
        .session_manager
        .compose_session_key("test", "chat1", "user1");
    let _ = gw
        .session_manager
        .get_or_create_session("test", "chat1", "user1")
        .await;
    gw.session_manager
        .add_message(&session_key, Message::system("sys"))
        .await;
    for i in 0..40 {
        let message = if i == 0 {
            Message::user(format!("  {}\n  old draft  ", "🧩".repeat(190)))
        } else if i % 2 == 0 {
            Message::user(format!("turn {i} content"))
        } else {
            Message::assistant(format!("turn {i} content"))
        };
        gw.session_manager.add_message(&session_key, message).await;
    }

    let incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/compress".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };

    assert!(gw.route_message(&incoming).await.is_ok());

    {
        let msgs = sent.lock().unwrap();
        let reply = msgs.last().map(|(_, t)| t.clone()).unwrap_or_default();
        assert!(reply.contains("Context compressed"));
        assert!(!reply.contains("⚠️"));
    }

    let updated = gw.session_manager.get_messages(&session_key).await;
    assert_eq!(updated.len(), 25);
    assert_eq!(updated[0].content.as_deref(), Some("sys"));
    assert_eq!(updated[1].role, MessageRole::Assistant);
    let summary = updated[1].content.as_deref().unwrap();
    let lines: Vec<_> = summary.lines().collect();
    assert!(lines[0].starts_with("[CONTEXT COMPACTION] Earlier conversation was compacted"));
    assert_eq!(lines.len(), 7);
    assert_eq!(lines[1], format!("• user: {}...", "🧩".repeat(177)));
    assert_eq!(lines[2], "• assistant: turn 1 content");
    assert_eq!(lines[6], "• assistant: turn 5 content");
    assert_eq!(updated[2].content.as_deref(), Some("turn 17 content"));
    assert_eq!(updated[24].content.as_deref(), Some("turn 39 content"));
}

#[tokio::test]
async fn gateway_context_compaction_keeps_short_history_and_rejects_stale_generation() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("user1");
    let gw = Gateway::new(sessions.clone(), dm, GatewayConfig::default());
    gw.register_adapter(
        "test",
        Arc::new(TestAdapter {
            messages: sent.clone(),
        }),
    )
    .await;
    let incoming = IncomingMessage {
        chat_id: "compaction-short".into(),
        ..test_incoming("/compress")
    };
    let admission = sessions
        .admit_session(
            &incoming.platform,
            &incoming.chat_id,
            &incoming.user_id,
            None,
        )
        .await
        .unwrap();
    let key = sessions.compose_session_key(&incoming.platform, &incoming.chat_id, &incoming.user_id);
    let history = [Message::system("Drafting instructions"), Message::user("Review this draft")];
    for message in &history {
        sessions.add_message(&key, message.clone()).await;
    }
    let outcome = gw.compress_context(&key, &admission.generation, 2).await;
    assert!(matches!(outcome, Some(CompressionOutcome::Unchanged)));
    assert_eq!(sessions.get_messages(&key).await, history);

    gw.route_message(&incoming).await.unwrap();
    assert_eq!(sessions.get_messages(&key).await, history);
    assert_eq!(
        *sent.lock().unwrap(),
        [(
            incoming.chat_id.clone(),
            "📦 Context compressed. Removed 0 old messages.".into(),
        )],
    );

    sessions.reset_session(&key).await;
    let new_message = Message::user("Start a new draft");
    sessions.add_message(&key, new_message.clone()).await;
    assert!(gw.compress_context(&key, &admission.generation, 0).await.is_none());
    assert!(gw
        .apply_command_result(
            &incoming,
            &key,
            GatewayCommandResult::CompressContext(String::new()),
            None,
            Some(admission.generation),
        )
        .await
        .unwrap());
    assert_eq!(sessions.get_messages(&key).await, [new_message]);
    assert_eq!(sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gateway_usage_text_includes_last_nous_credits_state() {
    hermes_core::credits::clear_last_nous_credits_state();
    hermes_core::credits::capture_nous_credits_from_pairs([
        ("x-nous-credits-version", "1"),
        ("x-nous-credits-remaining-micros", "12000000"),
        ("x-nous-credits-remaining-usd", "12.00"),
        ("x-nous-credits-subscription-micros", "5000000"),
        ("x-nous-credits-subscription-usd", "5.00"),
        ("x-nous-credits-subscription-limit-micros", "10000000"),
        ("x-nous-credits-subscription-limit-usd", "10.00"),
        ("x-nous-credits-rollover-micros", "0"),
        ("x-nous-credits-purchased-micros", "7000000"),
        ("x-nous-credits-purchased-usd", "7.00"),
        ("x-nous-credits-denominator-kind", "subscription_cap"),
        ("x-nous-credits-paid-access", "true"),
    ])
    .expect("capture credits");

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let dm_manager = DmManager::with_pair_behavior();
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    let text = gw.build_usage_text("test:chat:user").await;

    assert!(text.contains("Usage"));
    assert!(text.contains("Nous credits"));
    assert!(text.contains("Subscription: 50% remaining (50% used)"));
    hermes_core::credits::clear_last_nous_credits_state();
}

#[tokio::test]
async fn gateway_background_task_lifecycle_commands_work() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;

    let finish = Arc::new(tokio::sync::Semaphore::new(0));
    let permit = finish.clone();
    gw.set_message_handler(Arc::new(move |messages| {
        let permit = permit.clone();
        Box::pin(async move {
            match messages.last().and_then(|msg| msg.content.as_deref()) {
                Some("prepare timetable") => {
                    permit.acquire().await.unwrap().forget();
                    Ok("The northbound train departs at 9:15.".to_string())
                }
                Some("check source") => Err(GatewayError::Platform(
                    "timetable source unavailable".into(),
                )),
                other => panic!("unexpected background prompt: {other:?}"),
            }
        })
    }))
    .await;

    let last_text = || {
        let messages = sent.lock().unwrap();
        let (chat, text) = messages.last().expect("gateway sent a reply");
        assert_eq!(chat, "chat1");
        text.clone()
    };
    let task_id = |prompt: &str| {
        let start = format!("🔄 Background task started: \"{prompt}\"\n");
        let messages = sent.lock().unwrap();
        let (_, ack) = messages
            .iter()
            .find(|(chat, text)| chat == "chat1" && text.starts_with(&start))
            .expect("background task acknowledgement");
        ack.lines()
            .find_map(|line| line.strip_prefix("Task ID: "))
            .expect("background task ID")
            .to_string()
    };
    let wait_finished = |id: String| {
        let tasks = gw.background_tasks.clone();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let status = tasks.get_status(&id).expect("known background task");
                    if status != TaskStatus::Running {
                        break status;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("background task finished")
        }
    };

    gw.route_message(&test_incoming("/background list"))
        .await
        .unwrap();
    assert_eq!(last_text(), "No background tasks.");
    gw.route_message(&test_incoming("/background prepare timetable"))
        .await
        .unwrap();
    let running = task_id("prepare timetable");
    gw.route_message(&test_incoming(format!("/background status {running}")))
        .await
        .unwrap();
    assert_eq!(last_text(), format!("Task {running} is running"));
    gw.route_message(&test_incoming("/background list"))
        .await
        .unwrap();
    assert!(last_text().contains(&format!("- {running} [Running] prepare timetable")));

    finish.add_permits(1);
    assert_eq!(wait_finished(running.clone()).await, TaskStatus::Completed);
    assert_eq!(
        last_text(),
        format!("✅ Background task {running} completed:\nThe northbound train departs at 9:15.")
    );
    gw.route_message(&test_incoming(format!("/background status {running}")))
        .await
        .unwrap();
    assert_eq!(
        last_text(),
        format!("Task {running} completed.\nThe northbound train departs at 9:15.")
    );

    gw.route_message(&test_incoming("/background check source"))
        .await
        .unwrap();
    let failed = task_id("check source");
    assert_eq!(
        wait_finished(failed.clone()).await,
        TaskStatus::Failed("Platform error: timetable source unavailable".into())
    );
    assert_eq!(
        last_text(),
        format!("❌ Background task {failed} failed: Platform error: timetable source unavailable")
    );
    gw.route_message(&test_incoming(format!("/background status {failed}")))
        .await
        .unwrap();
    assert_eq!(
        last_text(),
        format!("Task {failed} failed: Platform error: timetable source unavailable")
    );
    gw.route_message(&test_incoming("/background status absent"))
        .await
        .unwrap();
    assert_eq!(last_text(), "Task absent not found");
    gw.route_message(&test_incoming("/background cancel absent"))
        .await
        .unwrap();
    assert_eq!(last_text(), "Task absent was not running or not found");
}

#[tokio::test]
async fn gateway_admin_approve_and_deny_affects_dm_authorization() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_ignore_behavior();
    dm_manager.add_admin("admin1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;

    let approve = IncomingMessage {
        platform: "test".into(),
        chat_id: "admin-chat".into(),
        user_id: "admin1".into(),
        text: "/approve user2".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&approve).await.is_ok());

    // user2 should now pass DM authorization, then fail because no handler is configured.
    let authorized_dm = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat-u2".into(),
        user_id: "user2".into(),
        text: "hello".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&authorized_dm).await.is_err());

    let deny = IncomingMessage {
        platform: "test".into(),
        chat_id: "admin-chat".into(),
        user_id: "admin1".into(),
        text: "/deny user2".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&deny).await.is_ok());

    // user2 should be denied again, and route should return Ok (silently denied).
    let denied_dm = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat-u2".into(),
        user_id: "user2".into(),
        text: "hello again".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&denied_dm).await.is_ok());
}

#[tokio::test]
async fn gateway_dm_access_commands_reject_a_paired_non_admin() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm = DmManager::with_ignore_behavior();
    dm.authorize_user("fixture-paired");
    dm.authorize_user("fixture-existing");
    let gw = Gateway::new(session_mgr, dm, GatewayConfig::default());
    gw.register_adapter(
        "test",
        Arc::new(TestAdapter {
            messages: sent.clone(),
        }),
    )
    .await;
    let mut incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "fixture-access-chat".into(),
        user_id: "fixture-paired".into(),
        text: String::new(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    for (command, label) in [
        ("/approve fixture-unapproved", "/approve"),
        ("/deny fixture-existing", "/deny"),
    ] {
        incoming.text = command.into();
        gw.route_message(&incoming).await.unwrap();
        let replies = std::mem::take(&mut *sent.lock().unwrap());
        assert_eq!(
            replies,
            [(
                incoming.chat_id.clone(),
                format!("🚫 {label} requires admin privileges."),
            )]
        );
    }
    let dm = gw.dm_manager.read().await;
    assert!(!dm.is_authorized("fixture-unapproved"));
    assert!(dm.is_authorized("fixture-existing"));
}

#[tokio::test]
async fn gateway_idle_commands_report_local_session_state_and_tool_acknowledgements() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm = DmManager::with_ignore_behavior();
    dm.authorize_user("fixture-user");
    let gw = Gateway::new(sessions.clone(), dm, GatewayConfig::default());
    gw.register_adapter(
        "test",
        Arc::new(TestAdapter {
            messages: sent.clone(),
        }),
    )
    .await;
    let mut incoming = IncomingMessage {
        platform: "test".into(),
        chat_id: "fixture-command-chat".into(),
        user_id: "fixture-user".into(),
        text: String::new(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    let first_chat = incoming.chat_id.clone();
    let other_chat = "fixture-other-chat";
    for (chat, command, expected) in [
        (
            first_chat.as_str(),
            "/reasoning",
            "Reasoning visibility: ON",
        ),
        (other_chat, "/think", "Reasoning visibility: ON"),
        (first_chat.as_str(), "/think", "Reasoning visibility: OFF"),
        (
            first_chat.as_str(),
            "/branch",
            "Current branch context: main",
        ),
        (
            first_chat.as_str(),
            "/branch fixture",
            "Branch context switched to: fixture",
        ),
        (
            first_chat.as_str(),
            "/branch",
            "Current branch context: fixture",
        ),
        (other_chat, "/branch", "Current branch context: main"),
        (
            first_chat.as_str(),
            "/tools",
            "Tools.\nRegistered MCP tools",
        ),
        (
            first_chat.as_str(),
            "/tools list fixture",
            "Tools (filter: `fixture`)",
        ),
        (
            first_chat.as_str(),
            "/tools enable fixture",
            "Tool enabled: `fixture`",
        ),
        (
            first_chat.as_str(),
            "/tools disable fixture",
            "Tool disabled: `fixture`",
        ),
        (
            first_chat.as_str(),
            "/queue fixture",
            "No active gateway turn is running.",
        ),
        (
            first_chat.as_str(),
            "/steer fixture",
            "Use /steer while a task is in flight.",
        ),
    ] {
        incoming.chat_id = chat.into();
        incoming.text = command.into();
        gw.route_message(&incoming).await.unwrap();
        let replies = std::mem::take(&mut *sent.lock().unwrap());
        assert_eq!(replies.len(), 1, "{command}: {replies:?}");
        assert_eq!(replies[0].0, chat);
        assert!(replies[0].1.contains(expected), "{command}: {replies:?}");
    }
    let first_key = sessions.compose_session_key("test", &first_chat, "fixture-user");
    let other_key = sessions.compose_session_key("test", other_chat, "fixture-user");
    assert!(sessions.get_messages(&first_key).await.is_empty());
    assert!(sessions.get_messages(&other_key).await.is_empty());
}

#[tokio::test]
async fn gateway_reload_mcp_and_status_reflect_runtime_state() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;

    let provider = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/provider openrouter".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&provider).await.is_ok());

    let profile = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/profile prod".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&profile).await.is_ok());

    let reload = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/reload_mcp".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&reload).await.is_ok());

    let status = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/status".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&status).await.is_ok());

    let msgs = sent.lock().unwrap();
    let status_text = msgs
        .iter()
        .rev()
        .find_map(|(_, text)| {
            if text.contains("Gateway status") {
                Some(text.clone())
            } else {
                None
            }
        })
        .expect("status response should exist");
    assert!(status_text.contains("provider: openrouter"));
    assert!(status_text.contains("profile: prod"));
    assert!(status_text.contains("mcp generation: 1"));
}

#[tokio::test]
async fn gateway_title_command_persists_and_surfaces_session_title() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let hooks = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr.clone(), dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;
    let mut registry = HookRegistry::new();
    registry.register_in_process(
        "session:title",
        Arc::new(RecordingHook {
            seen: hooks.clone(),
        }),
    );
    gw.set_hook_registry(Arc::new(registry)).await;

    let title = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat-title".into(),
        user_id: "user1".into(),
        text: "/title Release readiness".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&title).await.is_ok());
    let session_key = session_mgr.compose_session_key("test", "chat-title", "user1");
    assert_eq!(
        session_mgr.get_title(&session_key).await.as_deref(),
        Some("Release readiness")
    );

    let show_title = IncomingMessage {
        text: "/title".into(),
        ..title.clone()
    };
    assert!(gw.route_message(&show_title).await.is_ok());

    let status = IncomingMessage {
        text: "/status".into(),
        ..title.clone()
    };
    assert!(gw.route_message(&status).await.is_ok());

    let sessions = IncomingMessage {
        text: "/sessions".into(),
        ..title
    };
    assert!(gw.route_message(&sessions).await.is_ok());

    let msgs = sent.lock().unwrap();
    assert!(msgs
        .iter()
        .any(|(_, text)| text.contains("Session title set to: Release readiness")));
    assert!(msgs
        .iter()
        .any(|(_, text)| text.contains("Current session title: Release readiness")));
    assert!(msgs
        .iter()
        .any(|(_, text)| text.contains("- title: Release readiness")));
    assert!(msgs
        .iter()
        .any(|(_, text)| text.contains("title `Release readiness`")));
    drop(msgs);

    let hooks = hooks.lock().unwrap();
    let title_event = hooks
        .iter()
        .find(|(name, _)| name == "session:title")
        .expect("title hook emitted");
    assert_eq!(title_event.1["session_id"], serde_json::json!(session_key));
    assert_eq!(
        title_event.1["title"],
        serde_json::json!("Release readiness")
    );
}

#[tokio::test]
async fn gateway_title_command_mirrors_discord_thread_title() {
    for rename_error in [None, Some("title service unavailable")] {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let renames = Arc::new(Mutex::new(Vec::new()));
        let adapter = Arc::new(ThreadRenameAdapter {
            messages: sent.clone(),
            renames: renames.clone(),
            rename_error,
        });

        let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
        let mut dm_manager = DmManager::with_pair_behavior();
        dm_manager.authorize_user("user1");
        let gw = Gateway::new(session_mgr.clone(), dm_manager, GatewayConfig::default());
        gw.register_adapter("discord", adapter).await;

        let title = IncomingMessage {
            platform: "discord".into(),
            chat_id: "parent-channel".into(),
            user_id: "user1".into(),
            text: "/title Release readiness".into(),
            message_id: Some("msg-1".into()),
            thread_id: Some("thread-42".into()),
            is_dm: false,
        };

        assert!(gw.route_message(&title).await.is_ok());

        let session_key = session_mgr.compose_session_key("discord", "parent-channel", "user1");
        assert_eq!(
            session_mgr.get_title(&session_key).await.as_deref(),
            Some("Release readiness")
        );
        assert_eq!(
            *renames.lock().unwrap(),
            [("thread-42".to_string(), "Release readiness".to_string())]
        );
        let mut expected = "🏷 Session title set to: Release readiness".to_owned();
        if let Some(error) = rename_error {
            expected.push_str(&format!(
                "\n⚠️ Discord thread title mirror failed: {}",
                GatewayError::Platform(error.into())
            ));
        }
        assert!(sent.lock().unwrap().iter().any(|(_, text)| text == &expected));
    }
}

#[tokio::test]
async fn gateway_sessions_search_matches_title_without_cross_user_leakage() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });

    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr.clone(), dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;

    let target = session_mgr
        .get_or_create_session("test", "chat-target", "user1")
        .await;
    let target_key = session_mgr.compose_session_key(&target.platform, &target.chat_id, &target.user_id);
    session_mgr
        .set_title(&target_key, "AN-94 Prestige Barrel Build #2")
        .await;
    let filler = session_mgr
        .get_or_create_session("test", "chat-filler", "user1")
        .await;
    let filler_key = session_mgr.compose_session_key(&filler.platform, &filler.chat_id, &filler.user_id);
    session_mgr.set_title(&filler_key, "Filler Build").await;
    let other = session_mgr
        .get_or_create_session("test", "chat-secret", "user2")
        .await;
    let other_key = session_mgr.compose_session_key(&other.platform, &other.chat_id, &other.user_id);
    session_mgr
        .set_title(&other_key, "AN-94 someone else's secret")
        .await;

    let search = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat-search".into(),
        user_id: "user1".into(),
        text: "/sessions search an94".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&search).await.is_ok());
    gw.route_message(&IncomingMessage {
        text: "/sessions search unmatched-fixture".into(),
        ..search
    })
    .await
    .unwrap();

    let msgs = sent.lock().unwrap();
    assert_eq!(msgs.len(), 2);
    let (first_chat_id, reply) = &msgs[0];
    let (second_chat_id, no_matches) = &msgs[1];
    assert_eq!(first_chat_id, "chat-search");
    assert_eq!(second_chat_id, "chat-search");
    assert!(reply.contains("Sessions matching `an94`"));
    assert!(reply.contains("AN-94 Prestige Barrel Build #2"));
    assert!(reply.contains(&target_key));
    assert!(!reply.contains("Filler Build"));
    assert!(!reply.contains("secret"));
    assert!(!reply.contains(&other_key));
    assert_eq!(
        no_matches,
        "📚 No sessions matching `unmatched-fixture` found for your user."
    );
}

#[tokio::test]
async fn gateway_profile_command_applies_profile_yaml_overlay() {
    let tmp = tempfile::tempdir().unwrap();
    let _env = HermesHomeEnvGuard::set(tmp.path());
    let profiles_dir = tmp.path().join("profiles");
    std::fs::create_dir_all(&profiles_dir).unwrap();
    let profile_home = tmp.path().join("profile-home");
    std::fs::create_dir_all(&profile_home).unwrap();
    std::fs::write(
        profiles_dir.join("prod.yaml"),
        format!(
            "name: prod\nmodel: openrouter:qwen/qwen3-coder\npersonality: strict\nhome_dir: {}\n",
            profile_home.display()
        ),
    )
    .unwrap();
    std::fs::write(profiles_dir.join("aliases.json"), r#"{"work":"prod"}"#).unwrap();

    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;

    let profile = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/profile work".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&profile).await.is_ok());

    let status = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/status".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&status).await.is_ok());

    let msgs = sent.lock().unwrap();
    let profile_reply = msgs
        .iter()
        .find_map(|(_, text)| text.contains("Profile switched").then_some(text.clone()))
        .expect("profile reply should exist");
    assert!(profile_reply.contains("prod"));
    assert!(profile_reply.contains("requested 'work'"));
    assert!(profile_reply.contains("model=openrouter:qwen/qwen3-coder"));
    assert!(profile_reply.contains("provider=openrouter"));
    assert!(profile_reply.contains("personality=strict"));

    let status_text = msgs
        .iter()
        .rev()
        .find_map(|(_, text)| text.contains("Gateway status").then_some(text.clone()))
        .expect("status response should exist");
    assert!(status_text.contains("model: openrouter:qwen/qwen3-coder"));
    assert!(status_text.contains("provider: openrouter"));
    assert!(status_text.contains("profile: prod"));
    assert!(status_text.contains("personality: strict"));
    assert!(status_text.contains(&format!("home: {}", profile_home.display())));
}

#[tokio::test]
async fn gateway_profile_command_missing_file_preserves_label_with_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let _env = HermesHomeEnvGuard::set(tmp.path());

    let sent = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(TestAdapter {
        messages: sent.clone(),
    });
    let session_mgr = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gw = Gateway::new(session_mgr, dm_manager, GatewayConfig::default());
    gw.register_adapter("test", adapter).await;

    let profile = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/profile scratch".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&profile).await.is_ok());

    let status = IncomingMessage {
        platform: "test".into(),
        chat_id: "chat1".into(),
        user_id: "user1".into(),
        text: "/status".into(),
        message_id: None,
        thread_id: None,
        is_dm: true,
    };
    assert!(gw.route_message(&status).await.is_ok());

    let msgs = sent.lock().unwrap();
    assert!(msgs
        .iter()
        .any(|(_, text)| text.contains("Profile file not applied")));
    let status_text = msgs
        .iter()
        .rev()
        .find_map(|(_, text)| text.contains("Gateway status").then_some(text.clone()))
        .expect("status response should exist");
    assert!(status_text.contains("profile: scratch"));
}
