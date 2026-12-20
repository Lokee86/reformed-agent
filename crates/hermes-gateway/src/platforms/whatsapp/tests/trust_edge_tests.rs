use super::*;
use serde_json::{json, Value};

#[test]
fn dual_channel_context_aliases_accept_equivalent_and_single_snake_case() {
    let adapter = trust_adapter();
    let equivalent = json!({
        "channelContext": {"channelId": "120363001234567890@g.us", "senderId": "+1 (555) 123-4567", "body": "Pin", "id": "m-chan"},
        "channel_context": {"channel_id": "120363001234567890@g.us", "from": "15551234567@lid", "text": "Pin"}
    });
    let eq_ctx = adapter.extract_quoted_context(&equivalent).unwrap();
    assert_eq!(eq_ctx.kind, WhatsAppContextKind::Channel);
    assert!(eq_ctx.trust.is_trusted());
    assert_eq!(eq_ctx.message_id.as_deref(), Some("m-chan"));
    assert_eq!(eq_ctx.text.as_deref(), Some("Pin"));

    let snake_only = json!({
        "channelContext": null,
        "channel_context": {"channel_id": "120363001234567890@g.us", "from": "15551234567", "message_id": "m-snake", "text": "SnakePin"}
    });
    let sn_ctx = adapter.extract_quoted_context(&snake_only).unwrap();
    assert!(sn_ctx.trust.is_trusted());
    assert_eq!(sn_ctx.message_id.as_deref(), Some("m-snake"));
    assert_eq!(sn_ctx.text.as_deref(), Some("SnakePin"));

    let same_str = json!({
        "channelId": "120363001234567890@g.us",
        "quotedParticipant": "15551234567",
        "channelContext": "Aligned",
        "channel_context": " Aligned "
    });
    assert!(adapter
        .extract_quoted_context(&same_str)
        .unwrap()
        .trust
        .is_trusted());
}

#[test]
fn dual_channel_context_aliases_reject_identity_and_forwarding_conflicts() {
    use WhatsAppContextKind as K;
    use WhatsAppUntrustedReason as U;
    let adapter = trust_adapter();
    let ok =
        json!({"channel_id": "120363001234567890@g.us", "from": "15551234567", "body": "Safe"});
    assert_unverified_cases(
        &adapter,
        &[
            (
                json!({"channelContext": ok, "channel_context": {"channel_id": "999999@g.us", "from": "15551234567", "body": "Safe"}}),
                K::Channel,
                U::ConflictingMetadata,
            ),
            (
                json!({"channelContext": ok, "channel_context": {"channel_id": "120363001234567890@g.us", "from": "15559999999", "body": "Safe"}}),
                K::Channel,
                U::ConflictingMetadata,
            ),
            (
                json!({"channelContext": ok, "channel_context": {"channel_id": "120363001234567890@g.us", "from": "15551234567", "body": "Safe", "is_forwarded": true}}),
                K::Forwarded,
                U::ForwardedContext,
            ),
            (
                json!({"channelContext": "Broadcast", "channel_context": {"channel_id": "120363001234567890@g.us", "from": "15551234567", "forwarded": true}}),
                K::Forwarded,
                U::ForwardedContext,
            ),
        ],
    );
}

#[test]
fn dual_channel_context_aliases_reject_type_presence_and_text_conflicts() {
    use WhatsAppContextKind as K;
    use WhatsAppUntrustedReason as U;
    let adapter = trust_adapter();
    let ok =
        json!({"channel_id": "120363001234567890@g.us", "from": "15551234567", "body": "Safe"});
    assert_unverified_cases(
        &adapter,
        &[
            (
                json!({"channelContext": ok, "channel_context": "Broadcast"}),
                K::Channel,
                U::ConflictingMetadata,
            ),
            (
                json!({"channelContext": ok, "channel_context": 42}),
                K::Channel,
                U::ConflictingMetadata,
            ),
            (
                json!({"channelContext": ok, "channel_context": {"from": "15551234567", "body": "Safe"}}),
                K::Channel,
                U::ConflictingMetadata,
            ),
            (
                json!({"channelContext": ok, "channel_context": {"channel_id": "120363001234567890@g.us", "body": "Safe"}}),
                K::Channel,
                U::ConflictingMetadata,
            ),
            (
                json!({"channelContext": ok, "channel_context": {"channel_id": "120363001234567890@g.us", "from": "15551234567", "text": "Evil"}}),
                K::Channel,
                U::ConflictingMetadata,
            ),
            (
                json!({"channelId": "120363001234567890@g.us", "quotedParticipant": "15551234567", "channelContext": "Safe", "channel_context": "Evil"}),
                K::Channel,
                U::ConflictingMetadata,
            ),
        ],
    );
}

fn fill_tracker_to_capacity(adapter: &WhatsAppAdapter) {
    let cap = status_callbacks::DEFAULT_MAX_TRACKED_STATUS_MESSAGES;
    let mut seed = Vec::with_capacity(cap);
    seed.push(json!({"id": "m-oldest", "recipient_id": "15551234567", "status": "delivered", "timestamp": "100"}));
    for idx in 1..cap {
        seed.push(json!({"id": format!("m-{idx}"), "recipient_id": "15551234567", "status": "sent", "timestamp": "100"}));
    }
    let batch = adapter.ingest_status_callbacks(&status_payload(Value::Array(seed)));
    assert_eq!(batch.accepted.len(), cap);
    assert_eq!(
        adapter.recorded_delivery_status("m-oldest").unwrap().status,
        WhatsAppDeliveryStatus::Delivered
    );
}

#[test]
fn full_tracker_validates_all_status_groups_before_eviction() {
    use WhatsAppStatusRejectionReason as R;
    let new_item =
        json!({"id": "m-new", "recipient_id": "15551234567", "status": "sent", "timestamp": "110"});
    let stale_old = json!({"id": "m-oldest", "recipient_id": "15551234567", "status": "sent", "timestamp": "110"});

    for statuses in [json!([new_item, stale_old]), json!([stale_old, new_item])] {
        let adapter = WhatsAppAdapter::new(config()).unwrap();
        fill_tracker_to_capacity(&adapter);
        let batch = adapter.ingest_status_callbacks(&status_payload(statuses));
        assert_eq!(batch.accepted.len(), 1);
        assert_eq!(batch.accepted[0].message_id, "m-new");
        assert_eq!(
            rejected_pairs(&batch),
            vec![(Some("m-oldest"), R::ContradictoryTransition)]
        );
        assert_eq!(adapter.rejected_status_callback_count(), 1);
        assert!(adapter.recorded_delivery_status("m-new").is_some());
        assert!(adapter.recorded_delivery_status("m-oldest").is_none());
    }

    let valid_adapter = WhatsAppAdapter::new(config()).unwrap();
    fill_tracker_to_capacity(&valid_adapter);
    let ok = valid_adapter.ingest_status_callbacks(&status_payload(json!([
        {"id": "m-new", "recipient_id": "15551234567", "status": "sent", "timestamp": "110"},
        {"id": "m-oldest", "recipient_id": "15551234567", "status": "read", "timestamp": "110"}
    ])));
    assert_eq!((ok.accepted.len(), ok.rejected.len()), (2, 0));
    assert_eq!(
        valid_adapter
            .recorded_delivery_status("m-oldest")
            .unwrap()
            .status,
        WhatsAppDeliveryStatus::Read
    );
}

#[test]
fn boundary_control_chars_rejected_before_trimming_in_trust_path() {
    use WhatsAppContextKind as K;
    use WhatsAppUntrustedReason as U;
    let adapter = trust_adapter();
    let allow = &adapter.config().allow_from;
    let bad = [
        "15551234567\n",
        "\n15551234567",
        "15551234567\r",
        "\t15551234567",
    ];
    for id in bad {
        assert!(!context_trust::is_allowlisted_id(allow, id));
    }
    assert!(context_trust::is_allowlisted_id(allow, " 15551234567 "));

    assert_unverified_cases(
        &adapter,
        &[
            (
                json!({"quotedParticipant": "15551234567\n", "quotedBody": "Hi"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"quotedParticipant": "\t15551234567", "quotedBody": "Hi"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"channelId": "120363001234567890@g.us\n", "quotedParticipant": "15551234567"}),
                K::Channel,
                U::ChannelNotAllowlisted,
            ),
            (
                json!({"isGroup": true, "chatId": "120363001234567890@g.us\n", "quotedParticipant": "15557777777"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
        ],
    );

    let trimmed_text =
        json!({"quotedParticipant": " 15551234567 ", "quotedBody": "  Keep trimmed  \n"});
    let ctx = adapter.extract_quoted_context(&trimmed_text).unwrap();
    assert!(ctx.trust.is_trusted());
    assert_eq!(ctx.text.as_deref(), Some("Keep trimmed"));
}

#[test]
fn boundary_control_chars_rejected_before_trimming_in_status_callbacks() {
    use WhatsAppStatusRejectionReason as R;
    let adapter = WhatsAppAdapter::new(config()).unwrap();
    let bad = adapter.ingest_status_callbacks(&status_payload(json!([
        {"id": "w1\n", "recipient_id": "15551234567", "status": "sent", "timestamp": "100"},
        {"id": "\tw2", "recipient_id": "15551234567", "status": "sent", "timestamp": "100"},
        {"id": "r1", "recipient_id": "15551234567\n", "status": "sent", "timestamp": "100"},
        {"id": "r2", "recipient_id": "\r15551234567", "status": "sent", "timestamp": "100"},
        {"id": "t1", "recipient_id": "15551234567", "status": "sent", "timestamp": "100\n"}
    ])));
    assert!(bad.accepted.is_empty());
    assert_eq!(
        rejected_pairs(&bad),
        vec![
            (None, R::MissingMessageId),
            (None, R::MissingMessageId),
            (Some("r1"), R::MissingRecipientId),
            (Some("r2"), R::MissingRecipientId),
            (Some("t1"), R::InvalidTimestamp),
        ]
    );

    let wrap = |phone: &str| {
        json!({"object": "whatsapp_business_account", "entry": [{"changes": [{"field": "messages", "value": {
            "messaging_product": "whatsapp", "metadata": {"phone_number_id": phone},
            "statuses": [{"id": "p1", "recipient_id": "15551234567", "status": "sent", "timestamp": "100"}]
        }}]}]})
    };
    for bad_phone in ["phone-1\n", "\tphone-1"] {
        let res = adapter.ingest_status_callbacks(&wrap(bad_phone));
        assert_eq!(
            rejected_pairs(&res),
            vec![(Some("p1"), R::PhoneNumberIdMismatch)]
        );
    }
    assert_eq!(
        adapter
            .ingest_status_callbacks(&wrap(" phone-1 "))
            .accepted
            .len(),
        1
    );
}

#[test]
fn conflicting_group_flags_do_not_grant_group_only_trust() {
    use WhatsAppContextKind as K;
    use WhatsAppUntrustedReason as U;
    let adapter = trust_adapter();
    assert_unverified_cases(
        &adapter,
        &[
            (
                json!({"isGroup": true, "is_group": false, "chatId": "120363001234567890@g.us", "quotedParticipant": "15557777777"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"isGroup": false, "is_group": true, "chatId": "120363001234567890@g.us", "quotedParticipant": "15557777777"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"isGroup": "true", "is_group": false, "chatId": "120363001234567890@g.us", "quotedParticipant": "15557777777"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"isGroup": "yes", "chatId": "120363001234567890@g.us", "quotedParticipant": "15557777777"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
        ],
    );

    for trusted in [
        json!({"isGroup": true, "is_group": true, "chatId": "120363001234567890@g.us", "quotedParticipant": "15557777777"}),
        json!({"isGroup": null, "is_group": true, "chatId": "120363001234567890@g.us", "quotedParticipant": "15557777777"}),
        json!({"chatId": "120363001234567890@g.us", "quotedParticipant": "15557777777"}),
        json!({"isGroup": true, "is_group": false, "chatId": "120363001234567890@g.us", "quotedParticipant": "15551234567"}),
    ] {
        assert!(adapter
            .extract_quoted_context(&trusted)
            .unwrap()
            .trust
            .is_trusted());
    }
}

#[test]
fn malformed_user_jids_cannot_spoof_allowlisted_groups() {
    use WhatsAppContextKind as K;
    use WhatsAppUntrustedReason as U;
    let adapter = trust_adapter();
    assert_unverified_cases(
        &adapter,
        &[
            (
                json!({"isGroup": true, "chatId": "120363001234567890@g.us", "quotedParticipant": "120363001234567890@g.us@s.whatsapp.net"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"isGroup": true, "chatId": "120363001234567890@g.us", "quotedParticipant": "120363001234567890@g.us:1@s.whatsapp.net"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"isGroup": true, "chatId": "120363001234567890@g.us", "quotedParticipant": "120363001234567890@g.us@lid"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"isGroup": true, "chatId": "120363001234567890@g.us", "quotedParticipant": "120363000@newsletter@s.whatsapp.net"}),
                K::Quoted,
                U::SenderNotAllowlisted,
            ),
            (
                json!({"quotedParticipant": " \n ", "quotedBody": "Hi"}),
                K::Quoted,
                U::MissingSender,
            ),
        ],
    );
}

#[test]
fn allowlist_matching_validates_jid_syntax_and_preserves_identity_types() {
    let adapter = trust_adapter();
    let allow = &adapter.config().allow_from;
    for valid in [
        "+15551234567@s.whatsapp.net",
        "15551234567:2@lid",
        "15551234567@lid",
    ] {
        assert!(context_trust::is_allowlisted_id(allow, valid));
    }
    for invalid in [
        "15551234567:@s.whatsapp.net",
        "@s.whatsapp.net",
        "+@s.whatsapp.net",
        "++15551234567@s.whatsapp.net",
        "user@example.com",
        "foo@bar@g.us",
        "@g.us",
        "---",
    ] {
        assert!(!context_trust::is_allowlisted_id(allow, invalid));
    }

    let groups: Vec<String> = [
        "120363001234567890@g.us",
        "15551234567-1612345678@g.us",
        "alice",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert!(context_trust::is_allowlisted_id(
        &groups,
        "15551234567-1612345678@g.us"
    ));
    assert!(context_trust::is_allowlisted_id(&groups, "ALICE"));
    assert!(!context_trust::is_allowlisted_id(
        &groups,
        "120363001234567890"
    ));
    assert!(!context_trust::is_allowlisted_id(
        &groups,
        "120363001234567890@g.us@s.whatsapp.net"
    ));
    assert!(!context_trust::is_allowlisted_id(
        &groups,
        "alice@s.whatsapp.net"
    ));
}

#[test]
fn blank_configured_phone_number_id_fails_closed_while_none_stays_unpinned() {
    use WhatsAppStatusRejectionReason as R;
    let s1 =
        json!([{"id": "w1", "recipient_id": "15551234567", "status": "sent", "timestamp": "100"}]);
    let s2 =
        json!([{"id": "w2", "recipient_id": "15551234567", "status": "sent", "timestamp": "100"}]);
    let other = json!({"object": "whatsapp_business_account", "entry": [{"changes": [{"field": "messages", "value": {
        "messaging_product": "whatsapp", "metadata": {"phone_number_id": "phone-2"}, "statuses": s1
    }}]}]});
    let no_meta = json!({"entry": [{"changes": [{"value": {"statuses": s2}}]}]});

    for bad_pin in [" ", "", "phone-1\n"] {
        let adapter = WhatsAppAdapter::new(WhatsAppConfig {
            phone_number_id: Some(bad_pin.into()),
            ..config()
        })
        .unwrap();
        let (r1, r2) = (
            adapter.ingest_status_callbacks(&other),
            adapter.ingest_status_callbacks(&no_meta),
        );
        assert!(r1.accepted.is_empty() && r2.accepted.is_empty());
        assert_eq!(
            rejected_pairs(&r1),
            vec![(Some("w1"), R::PhoneNumberIdMismatch)]
        );
        assert_eq!(
            rejected_pairs(&r2),
            vec![(Some("w2"), R::PhoneNumberIdMismatch)]
        );
        assert_eq!(adapter.rejected_status_callback_count(), 2);
        assert!(adapter.recorded_delivery_status("w1").is_none());
    }

    let unpinned = WhatsAppAdapter::new(WhatsAppConfig {
        phone_number_id: None,
        ..config()
    })
    .unwrap();
    assert_eq!(unpinned.ingest_status_callbacks(&other).accepted.len(), 1);
    assert_eq!(unpinned.ingest_status_callbacks(&no_meta).accepted.len(), 1);
}

#[test]
fn status_callback_validates_recipient_syntax_before_normalization() {
    use WhatsAppStatusRejectionReason as R;
    let adapter = WhatsAppAdapter::new(config()).unwrap();
    let ok = adapter.ingest_status_callbacks(&status_payload(json!([
        {"id": "m1", "recipient_id": "+1 (555) 123-4567", "status": "sent", "timestamp": "100"},
        {"id": "m1", "recipient_id": "15551234567:7@s.whatsapp.net", "status": "delivered", "timestamp": "101"},
        {"id": "m1", "recipient_id": "+15551234567@s.whatsapp.net", "status": "delivered", "timestamp": "102"},
        {"id": "m1", "recipient_id": "15551234567@lid", "status": "read", "timestamp": "103"},
        {"id": "m1", "recipient_id": "15551234567:2@lid", "status": "read", "timestamp": "104"},
        {"id": "m2", "recipient_id": "1555.123.4567", "status": "sent", "timestamp": "100"},
        {"id": "m3", "recipient_id": "120363001234567890@g.us", "status": "sent", "timestamp": "100"},
        {"id": "m4", "recipient_id": "15551234567-1612345678@g.us", "status": "sent", "timestamp": "100"},
        {"id": "m5", "recipient_id": "120363000@newsletter", "status": "sent", "timestamp": "100"},
        {"id": "m6", "recipient_id": "status@broadcast", "status": "sent", "timestamp": "100"}
    ])));
    assert_eq!((ok.accepted.len(), ok.rejected.len()), (10, 0));

    for bad in [
        "evil15551234567@s.whatsapp.net",
        "15551234567abc@s.whatsapp.net",
        "15551234567:evil@s.whatsapp.net",
        "15551234567:@s.whatsapp.net",
        "15551234567@evil@s.whatsapp.net",
        "abc15551234567@lid",
        "@s.whatsapp.net",
        "++15551234567@s.whatsapp.net",
        "1555+123",
        "evil15551234567",
        "user@example.com",
        "@g.us",
        "foo@bar@g.us",
    ] {
        let res = adapter.ingest_status_callbacks(&status_payload(json!([
            {"id": "m1", "recipient_id": bad, "status": "deleted", "timestamp": "110"}
        ])));
        assert!(
            res.accepted.is_empty(),
            "recipient {bad} should be rejected"
        );
        assert_eq!(
            rejected_pairs(&res),
            vec![(Some("m1"), R::MissingRecipientId)]
        );
    }
    assert_eq!(
        adapter.recorded_delivery_status("m1").unwrap().status,
        WhatsAppDeliveryStatus::Read
    );
}
