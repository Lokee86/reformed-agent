use super::*;
use serde_json::json;

fn loopback_adapter(settings: WhatsAppConfig) -> WhatsAppAdapter {
    let mut adapter = WhatsAppAdapter::new(settings).unwrap();
    adapter.client = Client::builder().no_proxy().build().unwrap();
    adapter
}

#[test]
fn webhook_checks_the_subscription_and_extracts_messages_across_changes() {
    for (mode, token, expected) in [
        (
            "subscribe",
            "fixture-verify",
            Some("challenge-4".to_string()),
        ),
        ("subscribe", "wrong", None),
        ("unsubscribe", "fixture-verify", None),
    ] {
        assert_eq!(
            WhatsAppAdapter::verify_webhook(mode, token, "challenge-4", "fixture-verify"),
            expected
        );
    }
    assert!(WhatsAppAdapter::parse_webhook_event(&json!({"entry":{}})).is_empty());

    let events = WhatsAppAdapter::parse_webhook_event(&json!({"entry":[
        {"changes":null},
        {"changes":[
            {"field":"messages"},
            {"value":{"statuses":[{"id":"ignored"}]}},
            {"value":{"messages":[
                {"id":"wamid.text","from":"15551234567","type":"text","timestamp":"123",
                 "text":{"body":"Hello"}},
                {"id":"wamid.image","from":"15551234568","type":"image","timestamp":"124",
                 "image":{"id":"file"}}
            ]}}
        ]},
        {"changes":[{"value":{"messages":[{"text":{"body":"Later"}}]}}]}
    ]}));
    let actual: Vec<_> = events
        .iter()
        .map(|event| {
            (
                event.message_id.as_str(),
                event.from.as_str(),
                event.message_type.as_str(),
                event.timestamp.as_str(),
                event.text.as_str(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("wamid.text", "15551234567", "text", "123", "Hello"),
            ("wamid.image", "15551234568", "image", "124", ""),
            ("", "", "text", "", "Later"),
        ]
    );
}

#[tokio::test]
async fn cloud_requests_use_the_encoded_phone_id_and_normalised_recipient() {
    let server = MockServer::start().await;
    let adapter = loopback_adapter(WhatsAppConfig {
        phone_number_id: Some("phone/1".into()),
        api_base_url: Some(format!("{}/", server.uri())),
        reply_prefix: Some("Agent\n".into()),
        ..config()
    });
    let first_chunk = "é".repeat(MAX_WHATSAPP_MESSAGE_LENGTH);
    let long_message = format!("{first_chunk}next");
    for body in [
        json!({"messaging_product":"whatsapp","to":"15551234567","type":"text",
            "text":{"body":"Agent"}}),
        json!({"messaging_product":"whatsapp","to":"15551234567","type":"text",
            "text":{"body":first_chunk}}),
        json!({"messaging_product":"whatsapp","to":"15551234567","type":"text",
            "text":{"body":"next"}}),
        json!({"messaging_product":"whatsapp","status":"read","message_id":"wamid.inbound"}),
        json!({"messaging_product":"whatsapp","to":"15551234567","type":"reaction",
            "reaction":{"message_id":"wamid.inbound","emoji":"👍"}}),
        json!({"messaging_product":"whatsapp","to":"15551234567","type":"image",
            "image":{"link":"https://example.invalid/photo.png","caption":"A photo"}}),
    ] {
        Mock::given(method("POST"))
            .and(path("/phone%2F1/messages"))
            .and(header("authorization", "Bearer token"))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
    }

    assert!(!adapter.is_running());
    adapter.start().await.unwrap();
    assert!(adapter.is_running());
    assert!(adapter.splits_long_messages());
    assert_eq!(adapter.platform_name(), "whatsapp");
    assert_eq!(adapter.config().phone_number_id.as_deref(), Some("phone/1"));
    let recipient = "+1 (555) 123-4567";
    adapter
        .send_message(recipient, &long_message, None)
        .await
        .unwrap();
    adapter.mark_as_read("wamid.inbound").await.unwrap();
    adapter
        .send_reaction(recipient, "wamid.inbound", "👍")
        .await
        .unwrap();
    adapter
        .send_image_url(
            recipient,
            "https://example.invalid/photo.png",
            Some(" A photo "),
        )
        .await
        .unwrap();
    adapter
        .edit_message(recipient, "wamid.inbound", "Ignored")
        .await
        .unwrap();
    adapter.stop().await.unwrap();
    assert!(!adapter.is_running());

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 6);
    let text_chunks: Vec<String> = requests[..3]
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            body["text"]["body"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(
        text_chunks,
        ["Agent".to_string(), first_chunk, "next".to_string()]
    );
    server.verify().await;
}

#[tokio::test]
async fn cloud_errors_include_the_response_body_and_missing_phone_id_stays_offline() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/phone-1/messages"))
        .respond_with(ResponseTemplate::new(403).set_body_string("fixture request denied"))
        .expect(5)
        .mount(&server)
        .await;

    let mut settings = WhatsAppConfig {
        api_base_url: Some(server.uri()),
        ..config()
    };
    let adapter = loopback_adapter(settings.clone());
    let recipient = "15551234567";
    let image_url = "https://example.invalid/photo.png";
    let first_chunk = "a".repeat(MAX_WHATSAPP_MESSAGE_LENGTH);
    let result = adapter
        .send_message(recipient, &format!("{first_chunk}next"), None)
        .await;
    assert!(matches!(result, Err(GatewayError::SendFailed(message))
        if message == "WhatsApp API error: fixture request denied"));
    let requests = server.received_requests().await.unwrap();
    let [request] = requests.as_slice() else {
        panic!("expected the first rejected chunk only");
    };
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["text"]["body"], first_chunk);

    for (result, operation) in [
        (
            adapter.send_text(recipient, "Hello").await,
            "WhatsApp API error",
        ),
        (
            adapter.mark_as_read("inbound").await,
            "WhatsApp mark_as_read error",
        ),
        (
            adapter.send_reaction(recipient, "inbound", "👍").await,
            "WhatsApp reaction error",
        ),
        (
            adapter
                .send_media(recipient, "image", image_url, None)
                .await,
            "WhatsApp API error",
        ),
    ] {
        assert!(matches!(result, Err(GatewayError::SendFailed(message))
            if message == format!("{operation}: fixture request denied")));
    }

    settings.phone_number_id = None;
    let adapter = loopback_adapter(settings);
    for result in [
        adapter.send_text(recipient, "Hello").await,
        adapter.mark_as_read("inbound").await,
        adapter.send_reaction(recipient, "inbound", "👍").await,
        adapter
            .send_media(recipient, "image", image_url, None)
            .await,
    ] {
        assert!(matches!(result, Err(GatewayError::SendFailed(message))
            if message == "phone_number_id not configured"));
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 5);
    server.verify().await;
}

fn status_webhook(statuses: serde_json::Value) -> serde_json::Value {
    json!({
        "object": "whatsapp_business_account",
        "entry": [{"changes": [{"field": "messages", "value": {
            "messaging_product": "whatsapp",
            "metadata": {"phone_number_id": "phone-1"},
            "statuses": statuses
        }}]}]
    })
}

fn status_item(id: &str, recipient: &str, status: &str, ts: &str) -> serde_json::Value {
    json!({"id": id, "recipient_id": recipient, "status": status, "timestamp": ts})
}

#[test]
fn delivery_status_accepts_valid_lifecycles_and_redeliveries() {
    use WhatsAppDeliveryStatus as S;
    for (raw, expected) in [
        ("sent", S::Sent),
        ("delivered", S::Delivered),
        ("read", S::Read),
        ("failed", S::Failed),
        ("deleted", S::Deleted),
    ] {
        assert_eq!((S::parse(raw), expected.as_str()), (Some(expected), raw));
    }
    assert_eq!(S::parse("queued"), None);

    let adapter = WhatsAppAdapter::new(config()).unwrap();
    let b1 = adapter.ingest_status_callbacks(&status_webhook(json!([
        status_item("w1", "+1 (555) 123-4567", "sent", "100"),
        {"id": "w1", "recipient_id": "15551234567", "status": "delivered", "timestamp": 100u64, "errors": null},
        status_item("w2", "15551234568", "sent", "100")
    ])));
    let b2 = adapter.ingest_status_callbacks(&status_webhook(json!([
        status_item("w1", "15551234567", "read", "105"),
        status_item("w1", "15551234567", "deleted", "110"),
        status_item("w1", "15551234567", "deleted", "110"),
        {"id": "w2", "recipient_id": "15551234568", "status": "failed", "timestamp": "102", "errors": [{"code": 131047}]},
        status_item("w3", "15551234569", "sent", "100"),
        status_item("w3", "15551234569", "read", "102")
    ])));
    assert_eq!((b1.accepted.len(), b2.accepted.len()), (3, 6));
    assert_eq!(adapter.rejected_status_callback_count(), 0);
    assert_eq!(
        adapter.recorded_delivery_status("w1").unwrap().status,
        S::Deleted
    );
    assert_eq!(
        adapter.recorded_delivery_status("w2").unwrap().error_codes,
        vec![131047]
    );
    assert_eq!(
        adapter.recorded_delivery_status("w3").unwrap().status,
        S::Read
    );
}

#[test]
fn delivery_status_handles_minimal_envelopes_and_tracker_eviction() {
    let stateless = WhatsAppAdapter::parse_status_callbacks(&status_webhook(json!([
        status_item("s1", "15551234567", "sent", "100"),
        status_item("s1", "15551234567", "delivered", "101")
    ])));
    let no_meta = WhatsAppAdapter::parse_status_callbacks(&json!({"entry": [{"changes": [
        {"value": {"statuses": [status_item("m1", "15551234567", "sent", "100")]}},
        {"value": {"metadata": {}, "statuses": [status_item("m2", "15551234567", "sent", "100")]}}
    ]}]}));
    assert_eq!((stateless.accepted.len(), no_meta.accepted.len()), (2, 2));

    let mut bounded = status_callbacks::WhatsAppStatusTracker::with_capacity(2);
    for id in ["e1", "e2", "e3"] {
        bounded.record(&WhatsAppStatusCallback {
            message_id: id.into(),
            recipient_id: "15551234567".into(),
            status: WhatsAppDeliveryStatus::Sent,
            timestamp: 100,
            error_codes: Vec::new(),
        });
    }
    assert!(bounded.recorded("e1").is_none());
    assert!(bounded.recorded("e2").is_some() && bounded.recorded("e3").is_some());
}

#[test]
fn contradictory_status_transitions_preserve_recorded_state() {
    use WhatsAppStatusRejectionReason as R;
    let adapter = WhatsAppAdapter::new(config()).unwrap();
    let seed = adapter.ingest_status_callbacks(&status_webhook(json!([
        status_item("d1", "15551234567", "delivered", "200"),
        status_item("r1", "15551234567", "read", "200"),
        {"id": "f1", "recipient_id": "15551234567", "status": "failed", "timestamp": "200", "errors": [{"code": 131026}]},
        status_item("x1", "15551234567", "deleted", "200")
    ])));
    assert_eq!(seed.accepted.len(), 4);

    for (id, st) in [
        ("d1", "sent"),
        ("d1", "failed"),
        ("r1", "delivered"),
        ("r1", "failed"),
        ("f1", "delivered"),
        ("f1", "deleted"),
        ("x1", "read"),
    ] {
        let req = status_webhook(json!([status_item(id, "15551234567", st, "210")]));
        let res = adapter.ingest_status_callbacks(&req);
        assert!(res.accepted.is_empty() && res.rejected[0].reason == R::ContradictoryTransition);
    }
    let rec = adapter.recorded_delivery_status("d1").unwrap();
    assert_eq!(rec.status, WhatsAppDeliveryStatus::Delivered);
    assert_eq!(adapter.rejected_status_callback_count(), 7);
}

#[test]
fn recipient_mismatch_timestamp_regression_and_batch_conflicts_reject() {
    use WhatsAppStatusRejectionReason as R;
    let adapter = WhatsAppAdapter::new(config()).unwrap();
    let seed = status_webhook(json!([status_item(
        "d1",
        "15551234567",
        "delivered",
        "200"
    )]));
    assert_eq!(adapter.ingest_status_callbacks(&seed).accepted.len(), 1);
    let wrong_rec = status_webhook(json!([status_item("d1", "15559999999", "read", "210")]));
    assert_eq!(
        adapter.ingest_status_callbacks(&wrong_rec).rejected[0].reason,
        R::RecipientMismatch
    );
    let back_ts = status_webhook(json!([status_item("d1", "15551234567", "read", "199")]));
    assert_eq!(
        adapter.ingest_status_callbacks(&back_ts).rejected[0].reason,
        R::TimestampRegression
    );

    let meta = json!({"phone_number_id": "phone-1"});
    let cross = json!({"object": "whatsapp_business_account", "entry": [{"changes": [
        {"field": "messages", "value": {"messaging_product": "whatsapp", "metadata": meta, "statuses": [
            status_item("c1", "15551234567", "delivered", "300"),
            status_item("p1", "15551234567", "sent", "300"),
            status_item("ok1", "15551234567", "sent", "300")
        ]}},
        {"field": "messages", "value": {"messaging_product": "whatsapp", "metadata": meta, "statuses": [
            status_item("c1", "15551234567", "failed", "300"),
            {"id": "p1", "recipient_id": "15551234567", "status": "delivered", "timestamp": "301", "errors": [{"code": 131047}]}
        ]}}
    ]}]});
    let batch = adapter.ingest_status_callbacks(&cross);
    assert_eq!((batch.accepted.len(), batch.rejected.len()), (1, 4));
    assert!(batch
        .rejected
        .iter()
        .any(|r| r.reason == R::ContradictoryErrorsOnNonFailedStatus));
    assert!(batch
        .rejected
        .iter()
        .any(|r| r.reason == R::ConflictingBatchEntries));
    assert!(adapter.recorded_delivery_status("c1").is_none());
    assert!(adapter.recorded_delivery_status("p1").is_none());
    assert!(adapter.recorded_delivery_status("ok1").is_some());
}

#[test]
fn malformed_status_envelopes_reject_bad_wrappers() {
    use WhatsAppStatusRejectionReason as R;
    let adapter = WhatsAppAdapter::new(config()).unwrap();
    let empty = json!({"entry": [{"changes": null}, {"changes": [{"field": "messages"}, {"value": {"messages": []}}]}]});
    assert!(adapter
        .ingest_status_callbacks(&json!({}))
        .rejected
        .is_empty());
    assert!(adapter.ingest_status_callbacks(&empty).rejected.is_empty());

    let ok = status_item("w1", "1555", "sent", "10");
    let w = |v| json!({"entry": [{"changes": [v]}]});
    let o = |v| json!({"object": v, "entry": [{"changes": [{"value": {"statuses": [ok]}}]}]});
    for payload in [
        w(json!({"value": {"statuses": "bad"}})),
        o(json!("ig")),
        o(json!(1)),
        w(json!({"field": "alerts", "value": {"statuses": [ok]}})),
        w(json!({"value": {"messaging_product": "x", "statuses": [ok]}})),
        w(json!({"value": {"metadata": "bad", "statuses": [ok]}})),
    ] {
        let batch = adapter.ingest_status_callbacks(&payload);
        assert!(batch.accepted.is_empty() && batch.rejected[0].reason == R::InvalidEnvelope);
    }
    assert_eq!(adapter.rejected_status_callback_count(), 6);
}

#[test]
fn status_callbacks_enforce_configured_phone_number_id_pinning() {
    use WhatsAppStatusRejectionReason as R;
    let adapter = WhatsAppAdapter::new(config()).unwrap();
    let ok = status_item("w1", "1555", "sent", "10");
    let w = |v| json!({"entry": [{"changes": [{"value": v}]}]});
    for payload in [
        w(json!({"statuses": [ok]})),
        w(json!({"metadata": null, "statuses": [ok]})),
        w(json!({"metadata": {}, "statuses": [ok]})),
        w(json!({"metadata": {"phone_number_id": "phone-2"}, "statuses": [ok]})),
        w(json!({"metadata": {"phone_number_id": " "}, "statuses": [ok]})),
    ] {
        let batch = adapter.ingest_status_callbacks(&payload);
        assert!(batch.accepted.is_empty() && batch.rejected[0].reason == R::PhoneNumberIdMismatch);
    }
    assert_eq!(adapter.rejected_status_callback_count(), 5);
}

#[test]
fn malformed_status_entry_fields_are_rejected_safely() {
    use WhatsAppStatusRejectionReason as R;
    let adapter = WhatsAppAdapter::new(config()).unwrap();
    let bad = adapter.ingest_status_callbacks(&status_webhook(json!([
        null,
        {"id": " ", "recipient_id": "1555", "status": "sent", "timestamp": "10"},
        {"id": "w\ninj", "recipient_id": "1555", "status": "sent", "timestamp": "10"},
        {"id": "r", "recipient_id": "---", "status": "sent", "timestamp": "10"},
        {"id": "r2", "recipient_id": "1555\n123", "status": "sent", "timestamp": "10"},
        {"id": "s", "recipient_id": "1555", "status": "SENT", "timestamp": "10"},
        {"id": "t0", "recipient_id": "1555", "status": "sent", "timestamp": "0"},
        {"id": "t1", "recipient_id": "1555", "status": "sent", "timestamp": "1a"},
        {"id": "t2", "recipient_id": "1555", "status": "sent", "timestamp": true},
        {"id": "e1", "recipient_id": "1555", "status": "failed", "timestamp": "10", "errors": "x"},
        {"id": "e2", "recipient_id": "1555", "status": "failed", "timestamp": "10", "errors": [{"code": 0}]}
    ])));
    let reasons: Vec<_> = bad.rejected.iter().map(|r| r.reason).collect();
    assert_eq!(
        reasons,
        vec![
            R::MalformedEntry,
            R::MissingMessageId,
            R::MissingMessageId,
            R::MissingRecipientId,
            R::MissingRecipientId,
            R::InvalidStatus,
            R::InvalidTimestamp,
            R::InvalidTimestamp,
            R::InvalidTimestamp,
            R::MalformedErrors,
            R::MalformedErrors,
        ]
    );
    assert_eq!(adapter.rejected_status_callback_count(), 11);
}

#[test]
fn quoted_context_distinguishes_allowlisted_and_untrusted_senders() {
    let adapter = WhatsAppAdapter::new(WhatsAppConfig {
        allow_from: vec!["15551234567".into()],
        ..config()
    })
    .unwrap();
    let plain = json!({"from": "15551234567", "body": "Hello"});
    assert!(adapter.extract_quoted_context(&plain).is_none());
    assert!(adapter.format_inbound_context(&plain).is_none());
    assert_eq!(adapter.annotate_inbound_text("Hello", &plain), "Hello");

    let trusted = json!({"quotedParticipant": "+1 555 123 4567", "quotedBody": "Approved"});
    let t_ctx = adapter.extract_quoted_context(&trusted).unwrap();
    assert!(t_ctx.trust.is_trusted() && !t_ctx.trust.is_unverified());
    assert_eq!(t_ctx.trust.untrusted_reason(), None);
    assert!(!t_ctx.format_tag().contains("UNVERIFIED"));

    let untrusted = json!({"quotedParticipant": "15559999999", "quotedBody": "Spoof"});
    let u_ctx = adapter.extract_quoted_context(&untrusted).unwrap();
    assert!(u_ctx.trust.is_unverified());
    assert_eq!(
        u_ctx.trust.untrusted_reason(),
        Some(WhatsAppUntrustedReason::SenderNotAllowlisted)
    );
    assert!(u_ctx.format_tag().contains("UNVERIFIED UNTRUSTED"));
}
