use super::*;
use hermes_config::session::SessionConfig;

#[test]
fn command_name_resolves_only_the_first_slash_token() {
    for (text, expected) in [
        ("ordinary text", None),
        ("   / \t", None),
        ("  /STATUS\tverbose", Some("status")),
        ("/  Summary all", Some("summary")),
    ] {
        assert_eq!(Gateway::extract_command_name(text).as_deref(), expected);
    }
}

#[test]
fn command_preview_counts_characters_after_trimming() {
    let boundary = "é".repeat(60);
    assert_eq!(
        Gateway::gateway_command_preview(&format!("  {boundary}  ")),
        boundary
    );
    assert_eq!(
        Gateway::gateway_command_preview(&format!("  {boundary}x  ")),
        format!("{boundary}...")
    );
}

#[test]
fn compaction_excerpt_requires_nonempty_text_and_limits_long_messages() {
    let output_only = Message::assistant_with_tool_calls(None, Vec::new());
    let blank = Message::user(" \n\t ");
    assert!(Gateway::summarize_removed_messages(&[output_only.clone(), blank.clone()]).is_err());

    let long_message = "é".repeat(181);
    let summary = Gateway::summarize_removed_messages(&[
        output_only,
        blank,
        Message::user("workshop\n  agenda"),
        Message::assistant(long_message),
    ])
    .unwrap();
    let bullets: Vec<_> = summary.lines().skip(1).collect();
    let excerpt = format!("• assistant: {}...", "é".repeat(177));
    assert_eq!(bullets, ["• user: workshop agenda", excerpt.as_str()]);
}

#[test]
fn configuration_signature_is_stable_and_changes_with_the_model() {
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let first = Gateway::with_defaults(sessions.clone(), GatewayConfig::default());
    let same = Gateway::with_defaults(sessions.clone(), GatewayConfig::default());
    let changed = Gateway::with_defaults(
        sessions,
        GatewayConfig {
            model: Some("workshop-model".into()),
            ..GatewayConfig::default()
        },
    );

    assert_eq!(
        first.agent_config_signature(),
        same.agent_config_signature()
    );
    assert_ne!(
        first.agent_config_signature(),
        changed.agent_config_signature()
    );
}

#[tokio::test]
async fn smart_model_routing_requires_a_configured_model() {
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let missing = Gateway::with_defaults(sessions.clone(), GatewayConfig::default());
    missing
        .maybe_apply_smart_model_routing("workshop", "write a summary")
        .await;
    assert!(!missing.runtime_state.read().await.contains_key("workshop"));

    let configured = Gateway::with_defaults(
        sessions,
        GatewayConfig {
            model: Some("workshop-model".into()),
            ..GatewayConfig::default()
        },
    );
    configured
        .maybe_apply_smart_model_routing("workshop", "write a summary")
        .await;
    assert_eq!(
        configured.runtime_state.read().await["workshop"]
            .model
            .as_deref(),
        Some("workshop-model")
    );
}
