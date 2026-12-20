use std::collections::HashSet;

use super::*;
use crate::job::{CronJob, DeliverConfig, DeliverTarget};

fn allowed(names: &[&str]) -> HashSet<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn missing_or_malformed_owner_fails_closed() {
    let cur = allowed(&["read_file", "web_search"]);

    let err = validate_and_intersect_owner(None, &cur, None).unwrap_err();
    assert!(err.to_string().contains("no recorded owner"));

    let empty_platform = CronJobOwner {
        platform: "   ".to_string(),
        chat_id: None,
        user_id: None,
        tool_scope: vec!["read_file".to_string()],
    };
    assert!(validate_and_intersect_owner(Some(&empty_platform), &cur, None).is_err());

    let missing_ids = CronJobOwner {
        platform: "telegram".to_string(),
        chat_id: Some("123".to_string()),
        user_id: None,
        tool_scope: vec!["read_file".to_string()],
    };
    assert!(validate_and_intersect_owner(Some(&missing_ids), &cur, None).is_err());

    let empty_scope = CronJobOwner::local_cli(vec![]);
    assert!(validate_and_intersect_owner(Some(&empty_scope), &cur, None).is_err());

    let wildcard_scope = CronJobOwner::local_cli(vec!["*".to_string()]);
    assert!(validate_and_intersect_owner(Some(&wildcard_scope), &cur, None).is_err());

    let local_with_ids = CronJobOwner {
        platform: LOCAL_CLI_OWNER_PLATFORM.to_string(),
        chat_id: Some("123".to_string()),
        user_id: None,
        tool_scope: vec!["read_file".to_string()],
    };
    assert!(!local_with_ids.is_local_cli());
    assert!(validate_and_intersect_owner(Some(&local_with_ids), &cur, None).is_err());

    let unknown_platform = CronJobOwner {
        platform: "custom_unknown".to_string(),
        chat_id: Some("123".to_string()),
        user_id: Some("456".to_string()),
        tool_scope: vec!["read_file".to_string()],
    };
    assert!(validate_and_intersect_owner(Some(&unknown_platform), &cur, None).is_err());

    let wildcard_chat = CronJobOwner {
        platform: "telegram".to_string(),
        chat_id: Some("*".to_string()),
        user_id: Some("456".to_string()),
        tool_scope: vec!["read_file".to_string()],
    };
    assert!(validate_and_intersect_owner(Some(&wildcard_chat), &cur, None).is_err());

    let control_chat = CronJobOwner {
        platform: "telegram".to_string(),
        chat_id: Some("\n123".to_string()),
        user_id: Some("456".to_string()),
        tool_scope: vec!["read_file".to_string()],
    };
    assert!(validate_and_intersect_owner(Some(&control_chat), &cur, None).is_err());
}

#[test]
fn owner_update_forbids_clearing_reassignment_or_scope_widening() {
    let existing = CronJobOwner {
        platform: "telegram".to_string(),
        chat_id: Some("chat-1".to_string()),
        user_id: Some("user-1".to_string()),
        tool_scope: vec!["read_file".to_string(), "web_search".to_string()],
    };
    // Generic update cannot adopt an ownerless job, nor clear an existing owner.
    assert!(validate_owner_update(None, None).is_ok());
    assert!(validate_owner_update(None, Some(&existing)).is_err());
    assert!(validate_owner_update(Some(&existing), None).is_err());
    // Narrowing scope with identical identity is allowed.
    let narrowed = CronJobOwner {
        tool_scope: vec!["read_file".to_string()],
        ..existing.clone()
    };
    assert!(validate_owner_update(Some(&existing), Some(&narrowed)).is_ok());
    // Widening scope is rejected.
    let widened = CronJobOwner {
        tool_scope: vec!["read_file".to_string(), "terminal".to_string()],
        ..existing.clone()
    };
    assert!(validate_owner_update(Some(&existing), Some(&widened)).is_err());
    // Reassigning owner identity is rejected.
    let reassigned = CronJobOwner::local_cli(vec!["read_file".to_string()]);
    assert!(validate_owner_update(Some(&existing), Some(&reassigned)).is_err());
}

#[test]
fn fire_time_intersection_and_hard_disabled_tools_are_enforced() {
    let owner = CronJobOwner::local_cli(vec![
        "read_file".to_string(),
        "web_search".to_string(),
        "cronjob".to_string(),
        "revoked_tool".to_string(),
    ]);
    assert!(owner.is_local_cli());
    let cur = allowed(&["read_file", "cronjob", "newly_added_tool"]);

    let effective = validate_and_intersect_owner(Some(&owner), &cur, None).unwrap();
    assert_eq!(effective, allowed(&["read_file"]));
}

#[test]
fn platform_delivery_boundary_blocks_cross_platform_and_chat_override() {
    let owner = CronJobOwner {
        platform: "telegram".to_string(),
        chat_id: Some("chat-123".to_string()),
        user_id: Some("user-456".to_string()),
        tool_scope: vec!["read_file".to_string()],
    };
    assert!(!owner.is_local_cli());
    let cur = allowed(&["read_file"]);

    // Origin and same-platform same-chat delivery succeed.
    assert!(validate_and_intersect_owner(
        Some(&owner),
        &cur,
        Some(&DeliverConfig {
            target: DeliverTarget::Origin,
            platform: None,
        }),
    )
    .is_ok());
    assert!(validate_and_intersect_owner(
        Some(&owner),
        &cur,
        Some(&DeliverConfig {
            target: DeliverTarget::Telegram,
            platform: Some("chat-123".to_string()),
        }),
    )
    .is_ok());

    // Cross-platform delivery is rejected.
    let cross = validate_and_intersect_owner(
        Some(&owner),
        &cur,
        Some(&DeliverConfig {
            target: DeliverTarget::Discord,
            platform: Some("chat-123".to_string()),
        }),
    )
    .unwrap_err();
    assert!(cross.to_string().contains("exceeds owner platform"));

    // Same platform with hijacked chat_id is rejected.
    let hijack = validate_and_intersect_owner(
        Some(&owner),
        &cur,
        Some(&DeliverConfig {
            target: DeliverTarget::Telegram,
            platform: Some("chat-999".to_string()),
        }),
    )
    .unwrap_err();
    assert!(hijack.to_string().contains("does not match owner chat_id"));

    // Explicit platform delivery with missing destination is rejected.
    let missing_dest = validate_and_intersect_owner(
        Some(&owner),
        &cur,
        Some(&DeliverConfig {
            target: DeliverTarget::Telegram,
            platform: None,
        }),
    )
    .unwrap_err();
    assert!(missing_dest.to_string().contains("requires destination"));

    // Origin delivery with hijacked destination is rejected.
    let origin_hijack = validate_and_intersect_owner(
        Some(&owner),
        &cur,
        Some(&DeliverConfig {
            target: DeliverTarget::Origin,
            platform: Some("chat-999".to_string()),
        }),
    )
    .unwrap_err();
    assert!(origin_hijack
        .to_string()
        .contains("does not match owner chat_id"));

    // External owner with DeliverTarget::Origin and matching chat_id succeeds.
    assert!(validate_and_intersect_owner(
        Some(&owner),
        &cur,
        Some(&DeliverConfig {
            target: DeliverTarget::Origin,
            platform: owner.chat_id.clone(),
        }),
    )
    .is_ok());

    // External owner cannot escalate to local delivery.
    let local_escalate = validate_and_intersect_owner(
        Some(&owner),
        &cur,
        Some(&DeliverConfig {
            target: DeliverTarget::Local,
            platform: None,
        }),
    )
    .unwrap_err();
    assert!(local_escalate
        .to_string()
        .contains("exceeds owner platform"));
}

#[test]
fn legacy_cron_job_deserializes_with_none_owner_and_platform_names_cover_all_targets() {
    let job = CronJob::new("0 9 * * *", "check status");
    assert!(job.owner.is_none());
    let json = serde_json::to_string(&job).unwrap();
    assert!(!json.contains("\"owner\""));
    let parsed: CronJob = serde_json::from_str(&json).unwrap();
    assert!(parsed.owner.is_none());

    let owned = job.with_owner(CronJobOwner::local_cli(vec!["read_file".to_string()]));
    assert!(owned.owner.is_some());

    let targets = [
        (DeliverTarget::Origin, "origin"),
        (DeliverTarget::Local, "local"),
        (DeliverTarget::Inbox, "inbox"),
        (DeliverTarget::Telegram, "telegram"),
        (DeliverTarget::Discord, "discord"),
        (DeliverTarget::Slack, "slack"),
        (DeliverTarget::Email, "email"),
        (DeliverTarget::WhatsApp, "whatsapp"),
        (DeliverTarget::Signal, "signal"),
        (DeliverTarget::Matrix, "matrix"),
        (DeliverTarget::Mattermost, "mattermost"),
        (DeliverTarget::DingTalk, "dingtalk"),
        (DeliverTarget::Feishu, "feishu"),
        (DeliverTarget::WeCom, "wecom"),
        (DeliverTarget::Weixin, "weixin"),
        (DeliverTarget::BlueBubbles, "bluebubbles"),
        (DeliverTarget::Sms, "sms"),
        (DeliverTarget::HomeAssistant, "home_assistant"),
        (DeliverTarget::Ntfy, "ntfy"),
    ];
    for (target, expected) in targets {
        assert_eq!(deliver_target_platform_name(&target), expected);
    }
}

#[test]
fn inbox_delivery_enforces_owner_and_rejects_overrides_and_invalid_segments() {
    let cur = allowed(&["read_file"]);
    let inbox = DeliverConfig {
        target: DeliverTarget::Inbox,
        platform: None,
    };
    let inbox_override = DeliverConfig {
        target: DeliverTarget::Inbox,
        platform: Some("chat-123".to_string()),
    };
    let local = CronJobOwner::local_cli(vec!["read_file".to_string()]);
    let external = CronJobOwner {
        platform: "telegram".to_string(),
        chat_id: Some("chat-123".to_string()),
        user_id: Some("user-456".to_string()),
        tool_scope: vec!["read_file".to_string()],
    };

    assert!(validate_owner_for_delivery(None, &inbox).is_err());
    assert!(validate_owner_for_delivery(Some(&local), &inbox).is_ok());
    assert!(validate_owner_for_delivery(Some(&local), &inbox_override).is_err());
    assert!(validate_and_intersect_owner(Some(&external), &cur, Some(&inbox)).is_ok());
    assert!(validate_owner_for_delivery(Some(&external), &inbox_override).is_err());

    let colon_chat = CronJobOwner {
        chat_id: Some("chat:123".to_string()),
        ..external
    };
    assert!(validate_owner_for_delivery(Some(&colon_chat), &inbox).is_err());
}
