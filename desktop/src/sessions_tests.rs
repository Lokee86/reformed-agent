//! Unit tests for session parsing, Markdown AST rendering, and streaming translation.

use serde_json::json;

use crate::markdown::InlineNode;
use crate::markdown::MAX_INPUT_BYTES;
use crate::markdown::MarkdownBlock;
use crate::rpc::GatewayNotification;

use super::DEFAULT_SESSION_LIMIT;
use super::MAX_SESSION_LIMIT;
use super::MessageRole;
use super::MessageStatus;
use super::StreamAccumulator;
use super::StreamEvent;
use super::clamp_session_limit;
use super::parse_session_history;
use super::parse_session_list;
use super::parse_setup_status;
use super::parse_submit_ack;

#[test]
fn clamps_session_limits_and_parses_session_lists() {
    assert_eq!(clamp_session_limit(None), DEFAULT_SESSION_LIMIT);
    assert_eq!(clamp_session_limit(Some(0)), 1);
    assert_eq!(clamp_session_limit(Some(999)), MAX_SESSION_LIMIT);

    let page = parse_session_list(json!({
        "sessions": [
            {
                "id": "sess-1",
                "title": "Cedar Chat",
                "preview": "Cedar prompt",
                "started_at": 100,
                "updated_at": 200,
                "message_count": 2,
                "source": "desktop"
            }
        ],
        "next_offset": 1
    }))
    .expect("valid session list must parse");
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].id, "sess-1");
    assert_eq!(page.next_offset, Some(1));

    assert!(parse_session_list(json!("invalid")).is_err());
}

#[test]
fn parses_session_history_roles_and_sanitizes_markdown_blocks() {
    let history = parse_session_history(
        "fallback-id",
        json!({
            "session_id": "",
            "running": true,
            "messages": [
                { "id": "u1", "role": "user", "content": "Hello" },
                { "role": "assistant", "text": "**Safe** [bad](javascript:alert(1))" },
                { "role": "system", "content": "Sys note" },
                { "role": "error", "content": "Err note" }
            ]
        }),
    )
    .expect("valid history must parse");

    assert_eq!(history.session_id, "fallback-id");
    assert!(history.running);
    assert_eq!(history.message_count, 4);
    assert_eq!(history.messages[0].id, "u1");
    assert_eq!(history.messages[0].role, MessageRole::User);
    assert_eq!(history.messages[1].id, "msg-1");
    assert_eq!(history.messages[1].role, MessageRole::Assistant);
    assert_eq!(history.messages[2].role, MessageRole::System);
    assert_eq!(history.messages[3].role, MessageRole::Error);

    let has_safe_strong = history.messages[1].blocks.iter().any(|block| {
        matches!(
            block,
            MarkdownBlock::Paragraph { children }
                if children.iter().any(|node| matches!(node, InlineNode::Strong { .. }))
        )
    });
    assert!(has_safe_strong, "assistant markdown must parse to AST");
    let has_js_link = history.messages[1].blocks.iter().any(|block| {
        matches!(
            block,
            MarkdownBlock::Paragraph { children }
                if children.iter().any(|node| matches!(node, InlineNode::Link { .. }))
        )
    });
    assert!(!has_js_link, "javascript: link must be stripped from AST");

    assert!(parse_session_history("fallback", json!({})).is_err());
}

#[test]
fn parses_submit_ack_and_setup_status_variants() {
    let ack = parse_submit_ack(
        "s1".to_owned(),
        "sub-1".to_owned(),
        &json!({ "admission_id": "adm-1", "status": "queued" }),
    );
    assert_eq!(ack.admission_id.as_deref(), Some("adm-1"));
    assert_eq!(ack.status, "queued");

    assert_eq!(
        parse_setup_status(
            &json!({ "ready": true, "reason": "ready", "provider_configured": true })
        ),
        Some((true, "ready".to_owned(), true))
    );
    assert_eq!(
        parse_setup_status(&json!({ "ready": false })),
        Some((false, "no_model".to_owned(), false))
    );
    assert_eq!(parse_setup_status(&json!({})), None);
}

fn make_note(
    kind: &str,
    seq: u64,
    admission_id: Option<&str>,
    payload: serde_json::Value,
) -> GatewayNotification {
    GatewayNotification {
        kind: kind.to_owned(),
        session_id: Some("s1".to_owned()),
        seq: Some(seq),
        replay_epoch: Some("ep".to_owned()),
        admission_id: admission_id.map(str::to_owned),
        payload,
    }
}

#[test]
fn streams_start_delta_and_complete_events() {
    let mut acc = StreamAccumulator::default();
    assert_eq!(
        acc.translate(&make_note("session.info", 1, None, json!({}))),
        None
    );

    assert!(matches!(
        acc.translate(&make_note("message.start", 2, Some("adm-1"), json!({}))),
        Some(StreamEvent::MessageStart { message_id, .. }) if message_id == "adm-1"
    ));

    assert!(matches!(
        acc.translate(&make_note(
            "message.delta",
            3,
            Some("adm-1"),
            json!({ "text": "Hi **world**" }),
        )),
        Some(StreamEvent::MessageDelta { blocks, .. }) if !blocks.is_empty()
    ));

    assert!(matches!(
        acc.translate(&make_note(
            "message.complete",
            4,
            Some("adm-1"),
            json!({ "status": "complete" }),
        )),
        Some(StreamEvent::MessageComplete {
            content,
            status: MessageStatus::Complete,
            ..
        }) if content == "Hi **world**"
    ));
}

#[test]
fn handles_interrupted_failed_and_bounded_stream_eviction() {
    let mut acc = StreamAccumulator::default();
    let interrupted = make_note(
        "message.complete",
        5,
        None,
        json!({ "content": "Stopped", "status": "interrupted" }),
    );
    assert!(matches!(
        acc.translate(&interrupted),
        Some(StreamEvent::MessageComplete {
            message_id,
            content,
            status: MessageStatus::Interrupted,
            ..
        }) if message_id == "assistant-5" && content == "Stopped"
    ));

    let failed = make_note(
        "message.complete",
        6,
        None,
        json!({ "turn_id": "turn-6", "text": "", "status": "failed", "error": "boom" }),
    );
    assert!(matches!(
        acc.translate(&failed),
        Some(StreamEvent::MessageComplete {
            message_id,
            status: MessageStatus::Failed,
            error: Some(err),
            ..
        }) if message_id == "turn-6" && err == "boom"
    ));

    for idx in 0..34 {
        let id = format!("bulk-start-{idx}");
        let _ = acc.translate(&make_note("message.start", idx, Some(&id), json!({})));
    }
    let overflow = make_note(
        "message.delta",
        99,
        Some("bulk-delta-overflow"),
        json!({ "text": "x" }),
    );
    assert!(acc.translate(&overflow).is_some());
}

#[test]
fn caps_emitted_delta_to_max_input_bytes() {
    let mut acc = StreamAccumulator::default();
    let giant = "a".repeat(MAX_INPUT_BYTES + 64);
    let capped = acc.translate(&make_note(
        "message.delta",
        100,
        Some("capped-msg"),
        json!({ "text": giant }),
    ));
    assert!(matches!(
        capped,
        Some(StreamEvent::MessageDelta { delta, .. }) if delta.len() == MAX_INPUT_BYTES
    ));
    let tail = acc.translate(&make_note(
        "message.delta",
        101,
        Some("capped-msg"),
        json!({ "text": "overflow-tail" }),
    ));
    assert!(matches!(
        tail,
        Some(StreamEvent::MessageDelta { delta, .. }) if delta.is_empty()
    ));
}

#[test]
fn preserves_persistence_warning_and_correlates_shared_turn_completion() {
    let mut acc = StreamAccumulator::default();
    let start = acc.translate(&make_note(
        "message.start",
        10,
        None,
        json!({ "turn_id": "turn-shared-1" }),
    ));
    assert!(matches!(
        start,
        Some(StreamEvent::MessageStart { message_id, .. }) if message_id == "turn-shared-1"
    ));

    let delta = acc.translate(&make_note(
        "message.delta",
        11,
        None,
        json!({ "turn_id": "turn-shared-1", "text": "Unsaved **reply**" }),
    ));
    assert!(matches!(
        delta,
        Some(StreamEvent::MessageDelta { message_id, .. }) if message_id == "turn-shared-1"
    ));

    let complete = acc.translate(&make_note(
        "message.complete",
        12,
        None,
        json!({
            "text": "Unsaved **reply**",
            "status": "complete",
            "warning": "The reply was not saved: disk full",
            "reply_saved": false
        }),
    ));
    assert!(matches!(
        complete,
        Some(StreamEvent::MessageComplete {
            message_id,
            content,
            status: MessageStatus::Complete,
            warning: Some(warn),
            reply_saved: false,
            ..
        }) if message_id == "turn-shared-1"
            && content == "Unsaved **reply**"
            && warn.contains("disk full")
    ));
}

#[test]
fn falls_back_to_sequence_id_for_anonymous_delta() {
    let mut acc = StreamAccumulator::default();
    let anon_delta = acc.translate(&make_note(
        "message.delta",
        13,
        None,
        json!({ "text": "x" }),
    ));
    assert!(matches!(
        anon_delta,
        Some(StreamEvent::MessageDelta { message_id, .. }) if message_id == "assistant-13"
    ));
}

#[test]
fn skips_active_turn_tracking_when_session_id_is_missing() {
    let mut acc = StreamAccumulator::default();
    let mut start_note = make_note(
        "message.start",
        20,
        None,
        json!({ "turn_id": "turn-empty" }),
    );
    start_note.session_id = None;
    let start = acc.translate(&start_note);
    assert!(matches!(
        start,
        Some(StreamEvent::MessageStart {
            session_id,
            message_id,
            ..
        }) if session_id.is_empty() && message_id == "turn-empty"
    ));

    let mut complete_note = make_note(
        "message.complete",
        21,
        None,
        json!({ "text": "Done", "status": "complete" }),
    );
    complete_note.session_id = None;
    let complete = acc.translate(&complete_note);
    assert!(matches!(
        complete,
        Some(StreamEvent::MessageComplete {
            session_id,
            message_id,
            ..
        }) if session_id.is_empty() && message_id == "assistant-21"
    ));
}
