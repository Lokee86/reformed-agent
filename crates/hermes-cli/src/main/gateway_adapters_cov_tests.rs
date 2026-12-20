use super::*;

#[tokio::test]
async fn uncompiled_adapter_report_and_error_logging_cover_branches() {
    let mut cfg = hermes_config::GatewayConfig::default();
    cfg.platforms.insert(
        "telegram".to_string(),
        PlatformConfig {
            enabled: true,
            ..Default::default()
        },
    );
    report_uncompiled_gateway_adapters_with(&cfg, |_| Some("gateway-test"));

    #[cfg(feature = "gateway-discord")]
    {
        let sessions = Arc::new(SessionManager::new(Default::default()));
        let dm = DmManager::new(
            HashSet::new(),
            HashSet::new(),
            UnauthorizedDmBehavior::Ignore,
        );
        let gw = Gateway::new(sessions, dm, RuntimeGatewayConfig::default());
        register_or_log_adapter::<DiscordAdapter, &str>(
            &gw,
            "discord",
            "Discord",
            Err("init failed"),
        )
        .await;
    }

    #[cfg(feature = "gateway-wecom-callback")]
    {
        let mut wecom_cfg = hermes_config::GatewayConfig::default();
        let mut extra = std::collections::HashMap::new();
        extra.insert("corp_id".into(), serde_json::json!("corp"));
        extra.insert("corp_secret".into(), serde_json::json!("secret"));
        extra.insert("agent_id".into(), serde_json::json!("1000001"));
        extra.insert("token".into(), serde_json::json!("tok"));
        extra.insert("encoding_aes_key".into(), serde_json::json!("short"));
        wecom_cfg.platforms.insert(
            "wecom_callback".into(),
            PlatformConfig {
                enabled: true,
                extra,
                ..Default::default()
            },
        );
        let sessions = Arc::new(SessionManager::new(Default::default()));
        let dm = DmManager::new(
            HashSet::new(),
            HashSet::new(),
            UnauthorizedDmBehavior::Ignore,
        );
        let gw = Arc::new(Gateway::new(sessions, dm, RuntimeGatewayConfig::default()));
        let mut sidecars = Vec::new();
        register_gateway_adapters(&wecom_cfg, gw, &mut sidecars)
            .await
            .unwrap();
    }

    #[cfg(feature = "gateway-homeassistant")]
    {
        let sessions = Arc::new(SessionManager::new(Default::default()));
        let dm = DmManager::new(
            HashSet::new(),
            HashSet::new(),
            UnauthorizedDmBehavior::Ignore,
        );
        let gw = Arc::new(Gateway::new(sessions, dm, RuntimeGatewayConfig::default()));
        let mut sidecars = Vec::new();
        register_homeassistant_adapter::<&str>(&gw, &mut sidecars, Err("bad config")).await;
        assert!(gw.get_adapter("homeassistant").await.is_none());
        assert!(sidecars.is_empty());
    }
}
