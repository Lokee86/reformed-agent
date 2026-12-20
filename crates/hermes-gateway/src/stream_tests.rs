use super::*;

// -- StreamConfig -------------------------------------------------------

#[test]
fn stream_config_default() {
    let config = StreamConfig::default();
    assert_eq!(config.edit_interval_ms, 300);
    assert_eq!(config.buffer_threshold, 50);
    assert_eq!(config.max_message_length, 4096);
    assert_eq!(config.cursor, " ▉");
    assert_eq!(config.fresh_final_after_seconds, 60.0);
}

// -- StreamSegmentEvent -------------------------------------------------

#[test]
fn segment_event_variants() {
    let delta = StreamSegmentEvent::Delta("hello".into());
    assert_eq!(delta, StreamSegmentEvent::Delta("hello".into()));
    assert_ne!(delta, StreamSegmentEvent::SegmentBreak);
    assert_ne!(delta, StreamSegmentEvent::Done);

    let commentary = StreamSegmentEvent::Commentary("thinking...".into());
    assert_eq!(
        commentary,
        StreamSegmentEvent::Commentary("thinking...".into()),
    );
}

// -- StreamHandle -------------------------------------------------------

#[test]
fn stream_handle_new() {
    let handle = StreamHandle::new("telegram", "chat123");
    assert_eq!(handle.platform, "telegram");
    assert_eq!(handle.chat_id, "chat123");
    assert!(handle.message_id.is_none());
    assert!(handle.content.is_empty());
    assert!(handle.edit_supported);
    assert!(!handle.already_sent);
    assert!(!handle.final_response_sent);
    assert!(!handle.fallback_final_send);
    assert_eq!(handle.flood_strikes, 0);
    assert_eq!(handle.max_flood_strikes, 3);
    assert_eq!(handle.current_edit_interval_ms, 300);
    assert!(handle.last_sent_text.is_empty());
}

#[test]
fn stream_handle_preserves_defaults_when_reading_older_state() {
    let handle: StreamHandle = serde_json::from_value(serde_json::json!({
        "id": "legacy-stream",
        "platform": "test",
        "chat_id": "chat1",
        "message_id": "message1",
        "content": "Draft",
        "buffered_since_edit": 5,
        "created_at": "2026-01-01T00:00:00Z",
    }))
    .unwrap();

    assert!(handle.edit_supported);
    assert_eq!(handle.current_edit_interval_ms, 300);
    assert_eq!(handle.message_id.as_deref(), Some("message1"));
    assert_eq!(handle.content, "Draft");
}

// -- StreamManager ------------------------------------------------------

#[tokio::test]
async fn stream_manager_start_and_finish() {
    let manager = StreamManager::with_defaults();
    let handle = manager.start_stream("telegram", "chat1").await;
    let id = handle.id.clone();

    let content = manager.get_stream_content(&id).await;
    assert_eq!(content, Some(String::new()));

    let final_content = manager.finish_stream(&id).await;
    assert_eq!(final_content, Some(String::new()));

    assert!(manager.get_stream_content(&id).await.is_none());
}

#[tokio::test]
async fn stream_manager_update_and_flush() {
    let manager = StreamManager::new(StreamConfig {
        edit_interval_ms: u64::MAX,
        buffer_threshold: 5,
        ..StreamConfig::default()
    });

    let id = manager.start_stream("telegram", "chat1").await.id;
    assert_eq!(manager.update_stream(&id, "hi").await, Some(false));
    assert_eq!(manager.update_stream(&id, " there").await, Some(true));

    manager.set_message_id(&id, "message1").await;
    {
        let mut streams = manager.streams.write().await;
        let handle = streams.get_mut(&id).unwrap();
        assert_eq!(handle.message_id.as_deref(), Some("message1"));
        handle.last_edit_at = Some(jiff::Timestamp::new(0, 0).unwrap());
    }

    assert_eq!(manager.update_stream(&id, "!").await, Some(false));
    assert_eq!(manager.update_stream(&id, " See you.").await, Some(true));
    assert_eq!(
        manager.finish_stream(&id).await.as_deref(),
        Some("hi there! See you.")
    );
}

#[test]
fn stream_manager_split_content_short() {
    let config = StreamConfig {
        max_message_length: 100,
        ..Default::default()
    };
    let manager = StreamManager::new(config);
    let chunks = manager.split_content("short message");
    assert_eq!(chunks.len(), 1);
}

#[test]
fn stream_manager_split_content_long() {
    let config = StreamConfig {
        max_message_length: 10,
        ..Default::default()
    };
    let manager = StreamManager::new(config);
    let long = "abc\ndefghij\nklmn";
    assert_eq!(manager.config().max_message_length, 10);
    assert!(!manager.should_split("1234567890"));
    assert!(manager.should_split("12345678901"));
    assert!(manager.should_split(long));
    let chunks = manager.split_content(long);
    assert_eq!(chunks, ["abc\n", "defghij\n", "klmn"]);
    assert_eq!(
        manager.split_content("abcdefghij\nklmnopqrst"),
        ["abcdefghij", "\n", "klmnopqrst"]
    );
}

#[test]
fn stream_manager_split_content_zero_limit_returns_unsplit() {
    let manager = StreamManager::new(StreamConfig {
        max_message_length: 0,
        ..Default::default()
    });
    assert!(!manager.should_split("hello world"));
    assert_eq!(manager.split_content("hello world"), ["hello world"]);
    assert_eq!(manager.split_content(""), [""]);
}

#[test]
fn stream_manager_split_content_utf8_boundaries_and_wide_chars() {
    for (max_len, text, expected) in [
        (3, "a🦀b", vec!["a", "🦀", "b"]),
        (
            2,
            "日本語\nテスト",
            vec!["日", "本", "語", "\n", "テ", "ス", "ト"],
        ),
        (5, "éé\nééé", vec!["éé\n", "éé", "é"]),
        (1, "🔥é", vec!["🔥", "é"]),
    ] {
        let manager = StreamManager::new(StreamConfig {
            max_message_length: max_len,
            ..Default::default()
        });
        let chunks = manager.split_content(text);
        assert_eq!(chunks, expected, "max_len={max_len} text={text:?}");
        assert_eq!(chunks.concat(), text);
    }
}

// -- StreamConsumer -----------------------------------------------------

#[test]
fn consumer_new_defaults() {
    let c = StreamConsumer::new("telegram", "chat1", StreamConfig::default());
    assert_eq!(c.platform(), "telegram");
    assert_eq!(c.chat_id(), "chat1");
    assert!(c.message_id().is_none());
    assert!(c.accumulated().is_empty());
    assert!(!c.already_sent());
    assert!(!c.final_response_sent());
    assert!(!c.final_content_delivered());
    assert!(c.edit_supported());
    assert!(!c.fallback_final_send());
    assert_eq!(c.flood_strikes(), 0);
    assert_eq!(c.current_edit_interval_ms(), 300);
}

#[test]
fn consumer_on_delta_accumulates() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("Hello");
    c.on_delta(", world!");
    assert_eq!(c.accumulated(), "Hello, world!");
}

#[test]
fn consumer_empty_delta_ignored() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("");
    assert!(c.accumulated().is_empty());
}

#[test]
fn consumer_display_text_with_cursor() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("streaming");
    assert_eq!(c.get_display_text(false), "streaming ▉");
    assert_eq!(c.get_display_text(true), "streaming");
}

#[test]
fn consumer_display_text_no_cursor() {
    let config = StreamConfig {
        cursor: String::new(),
        ..Default::default()
    };
    let mut c = StreamConsumer::new("tg", "c1", config);
    c.on_delta("streaming");
    assert_eq!(c.get_display_text(false), "streaming");
    assert_eq!(c.get_display_text(true), "streaming");
}

#[test]
fn consumer_mark_edit_success() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("hello");
    c.mark_edit_success("msg_42");

    assert_eq!(c.message_id(), Some("msg_42"));
    assert!(c.already_sent());
    assert_eq!(c.flood_strikes(), 0);
    assert_eq!(c.last_sent_text, "hello ▉");
}

#[test]
fn consumer_flood_backoff() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("text");
    c.mark_edit_success("msg_1");

    // First flood strike doubles interval and does NOT disable edits.
    c.mark_edit_failed(true);
    assert_eq!(c.flood_strikes(), 1);
    assert_eq!(c.current_edit_interval_ms(), 600);
    assert!(c.edit_supported());

    // Second flood strike
    c.mark_edit_failed(true);
    assert_eq!(c.flood_strikes(), 2);
    assert_eq!(c.current_edit_interval_ms(), 1200);
    assert!(c.edit_supported());

    // Third strike disables edits and enters fallback.
    c.mark_edit_failed(true);
    assert_eq!(c.flood_strikes(), 3);
    assert!(!c.edit_supported());
    assert!(c.fallback_final_send());
}

#[test]
fn consumer_non_flood_failure_immediate_fallback() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("text");
    c.mark_edit_success("msg_1");

    c.mark_edit_failed(false);
    assert!(!c.edit_supported());
    assert!(c.fallback_final_send());
    assert!(c.already_sent());
}

#[test]
fn consumer_rate_limited_error_uses_flood_backoff() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("text");
    c.mark_edit_success("msg_1");

    c.mark_edit_failed_for_error(&GatewayError::SendFailed(
        "Too Many Requests: retry after 3".into(),
    ));

    assert_eq!(c.flood_strikes(), 1);
    assert_eq!(c.current_edit_interval_ms(), 600);
    assert!(c.edit_supported());
    assert!(!c.fallback_final_send());
}

#[test]
fn consumer_permanent_send_error_falls_back_immediately() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("text");
    c.mark_edit_success("msg_1");

    c.mark_edit_failed_for_error(&GatewayError::SendFailed(
        "Forbidden: bot was blocked by the user".into(),
    ));

    assert_eq!(c.flood_strikes(), 0);
    assert!(!c.edit_supported());
    assert!(c.fallback_final_send());
    assert!(c.already_sent());
}

#[test]
fn consumer_continuation_text() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("Hello world, ");
    c.mark_edit_success("msg_1");

    // Simulate fallback: the visible prefix is "Hello world, " (cursor stripped).
    c.mark_edit_failed(false);

    let full = "Hello world, this is the rest";
    let cont = c.continuation_text(full);
    assert_eq!(cont, "this is the rest");
}

#[test]
fn consumer_continuation_no_prefix() {
    let c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    let cont = c.continuation_text("brand new text");
    assert_eq!(cont, "brand new text");
}

#[test]
fn consumer_needs_new_message() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    assert!(c.needs_new_message());

    c.mark_edit_success("msg_1");
    assert!(!c.needs_new_message());
}

#[test]
fn consumer_reset_segment() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("data");
    c.mark_edit_success("msg_1");
    c.fallback_final_send = true;
    c.fallback_prefix = "prefix".to_string();
    c.mark_done();

    c.on_segment_break();
    assert_eq!(c.get_display_text(true), "data");
    c.reset_segment_preserve_no_edit();

    assert!(c.message_id().is_none());
    assert!(c.accumulated().is_empty());
    assert!(c.last_sent_text.is_empty());
    assert!(!c.fallback_final_send());
    assert!(c.fallback_prefix.is_empty());
    assert!(!c.final_response_sent());
    assert!(!c.final_content_delivered());
}

#[test]
fn consumer_reset_segment_preserve_no_edit() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.message_id = Some("__no_edit__".to_string());
    c.on_delta("data");

    c.reset_segment_preserve_no_edit();
    assert_eq!(c.message_id(), Some("__no_edit__"));
    assert!(!c.accumulated().is_empty());
}

#[test]
fn consumer_is_redundant_edit() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    assert!(!c.is_redundant_edit("anything"));

    c.on_delta("hello");
    c.mark_edit_success("msg_1");
    assert!(c.is_redundant_edit("hello ▉"));
    assert!(!c.is_redundant_edit("hello world ▉"));
}

#[test]
fn consumer_should_flush_empty() {
    let c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    assert!(!c.should_flush());
}

#[test]
fn consumer_should_flush_buffer_threshold() {
    let config = StreamConfig {
        buffer_threshold: 5,
        ..Default::default()
    };
    let mut c = StreamConsumer::new("tg", "c1", config);
    c.on_delta("hi");
    // 2 chars < threshold 5 and no prior edit -> no flush
    assert!(!c.should_flush());

    c.on_delta("hello");
    // 7 chars >= threshold 5 -> flush
    assert!(c.should_flush());
}

#[test]
fn consumer_should_flush_small_delta_after_edit_interval() {
    let config = StreamConfig {
        edit_interval_ms: 0,
        ..StreamConfig::default()
    };
    let mut consumer = StreamConsumer::new("test", "chat1", config);
    consumer.on_delta("hi");
    assert!(!consumer.should_flush());

    consumer.mark_edit_success("message1");
    consumer.on_delta("!");
    assert_eq!(consumer.config().edit_interval_ms, 0);
    assert!(consumer.should_flush());
}

#[test]
fn consumer_should_flush_not_when_edits_disabled() {
    let config = StreamConfig {
        buffer_threshold: 2,
        ..Default::default()
    };
    let mut c = StreamConsumer::new("tg", "c1", config);
    c.on_delta("lots of text");
    c.edit_supported = false;
    assert!(!c.should_flush());
}

#[test]
fn consumer_mark_done() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.on_delta("response");
    c.already_sent = true;
    c.mark_done();
    assert!(c.final_response_sent());
    assert!(c.final_content_delivered());
}

#[test]
fn consumer_mark_done_no_content() {
    let mut c = StreamConsumer::new("tg", "c1", StreamConfig::default());
    c.already_sent = true;
    c.mark_done();
    assert!(!c.final_response_sent());
    assert!(!c.final_content_delivered());
}

#[test]
fn consumer_fresh_final_threshold_is_configurable_and_sentinel_safe() {
    let mut disabled = StreamConsumer::new(
        "tg",
        "c1",
        StreamConfig {
            fresh_final_after_seconds: 0.0,
            ..StreamConfig::default()
        },
    );
    disabled.on_delta("preview");
    disabled.mark_edit_success("msg_1");
    assert!(!disabled.should_send_fresh_final(true));

    let mut no_edit = StreamConsumer::new(
        "tg",
        "c1",
        StreamConfig {
            fresh_final_after_seconds: 0.001,
            ..StreamConfig::default()
        },
    );
    no_edit.on_delta("preview");
    no_edit.mark_edit_success("__no_edit__");
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert!(!no_edit.should_send_fresh_final(true));
}

#[test]
fn consumer_fresh_final_marks_only_turn_final_segments_delivered() {
    let mut c = StreamConsumer::new(
        "telegram",
        "chat",
        StreamConfig {
            fresh_final_after_seconds: 0.001,
            ..StreamConfig::default()
        },
    );
    c.on_delta("preamble");
    c.mark_edit_success("preview");
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert!(c.should_send_fresh_final(true));

    c.mark_fresh_final_success("fresh-preamble", false);
    assert!(!c.final_response_sent());
    assert!(!c.final_content_delivered());

    c.reset_segment();
    c.on_delta("final answer");
    c.mark_edit_success("final-preview");
    c.mark_fresh_final_success("fresh-final", true);
    assert!(c.final_response_sent());
    assert!(c.final_content_delivered());
}
