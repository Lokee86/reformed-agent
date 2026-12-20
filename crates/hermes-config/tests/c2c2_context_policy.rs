//! C2C-2 context_policy configuration and compaction semantics tests.

use hermes_config::{CompactionPolicy, ContextPolicyConfig, GatewayConfig, StateMode};

#[test]
fn context_policy_defaults_and_file_backed_fail_closed_semantics() {
    let std_cfg = ContextPolicyConfig::default();
    assert!(std_cfg.is_default());
    assert_eq!(
        std_cfg.effective_compaction_policy(),
        CompactionPolicy::Allow
    );
    assert!(std_cfg.allows_automatic_compaction());
    assert!(std_cfg.allows_hidden_summariser());

    let fb_default = ContextPolicyConfig {
        state_mode: StateMode::FileBacked,
        compaction_policy: None,
    };
    assert!(!fb_default.is_default());
    assert_eq!(
        fb_default.effective_compaction_policy(),
        CompactionPolicy::Forbid
    );
    assert!(!fb_default.allows_automatic_compaction());
    assert!(!fb_default.allows_hidden_summariser());

    let fb_disclose = ContextPolicyConfig {
        state_mode: StateMode::FileBacked,
        compaction_policy: Some(CompactionPolicy::Disclose),
    };
    assert_eq!(
        fb_disclose.effective_compaction_policy(),
        CompactionPolicy::Disclose
    );
    assert!(fb_disclose.allows_automatic_compaction());
    assert!(!fb_disclose.allows_hidden_summariser());

    let parsed: GatewayConfig = serde_yaml::from_str(
        "context_policy:\n  state_mode: file_backed\n  compaction_policy: forbid\n",
    )
    .unwrap();
    assert_eq!(parsed.context_policy.state_mode, StateMode::FileBacked);
    assert_eq!(
        parsed.context_policy.effective_compaction_policy(),
        CompactionPolicy::Forbid
    );
}
