use super::*;
use std::sync::Arc;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn approval_request(command: &str, description: &str) -> GatewayApprovalRequest {
    GatewayApprovalRequest {
        request_id: "req-fixture".to_string(),
        session_key: "sess-fixture".to_string(),
        command: command.to_string(),
        description: description.to_string(),
        pattern_key: "fixture".to_string(),
        pattern_keys: Vec::new(),
        allow_permanent: false,
    }
}

fn adapter_for_server(
    api_base: String,
    disable_link_previews: bool,
    reply_to_mode: &str,
) -> TelegramAdapter {
    let mut cfg: TelegramConfig = serde_json::from_value(serde_json::json!({
        "token": "fake_token_12345",
        "rich_messages": true,
        "disable_link_previews": disable_link_previews,
        "reply_to_mode": reply_to_mode
    }))
    .expect("valid telegram config");
    cfg.parse_markdown = false;
    let mut adapter = TelegramAdapter::new(cfg).expect("telegram adapter");
    adapter.api_base = api_base;
    adapter
}

async fn mount_send_message_ok(server: &MockServer, message_id: i64) {
    Mock::given(method("POST"))
        .and(path("/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": { "message_id": message_id }
        })))
        .mount(server)
        .await;
}

async fn last_send_message_body(server: &MockServer) -> serde_json::Value {
    server
        .received_requests()
        .await
        .expect("recorded mock requests")
        .into_iter()
        .rfind(|req| req.url.path().ends_with("/sendMessage"))
        .expect("at least one sendMessage request")
        .body_json::<serde_json::Value>()
        .expect("json request body")
}

fn callback_query(id: &str, data: &str, chat_id: Option<i64>, from_id: i64) -> CallbackQuery {
    let mut payload = serde_json::json!({
        "id": id,
        "from": { "id": from_id, "is_bot": false, "first_name": "Fixture" },
        "data": data,
    });
    if let Some(chat) = chat_id {
        payload["message"] = serde_json::json!({
            "message_id": 77,
            "date": 0,
            "chat": { "id": chat, "type": "supergroup" }
        });
    }
    serde_json::from_value(payload).expect("valid callback query fixture")
}

fn spawn_blocking_guard(
    session: &'static str,
    command: String,
) -> std::thread::JoinHandle<approval::CommandGuardResult> {
    std::thread::spawn(move || {
        approval::check_all_command_guards_with_context(
            &command,
            "local",
            approval::CommandGuardContext {
                gateway: true,
                ask: true,
                session_key: Some(session.to_string()),
                gateway_approval_timeout: Duration::from_secs(10),
                tirith_result: Ok(Some(approval::TirithResult::allow())),
                ..approval::CommandGuardContext::default()
            },
            None,
        )
        .expect("approval guard should settle")
    })
}

#[test]
fn exact_command_and_description_boundaries_allow_or_refuse() {
    let exact = approval_request(
        &"a".repeat(APPROVAL_COMMAND_MAX_CHARS),
        &"d".repeat(APPROVAL_DESCRIPTION_MAX_CHARS),
    );
    assert_eq!(
        approval_refusal_reason(&exact, &format_approval_card_text(&exact, true)),
        None
    );

    let multiline = approval_request("echo one\n\techo two", "multiline reason");
    assert_eq!(
        approval_refusal_reason(&multiline, &format_approval_card_text(&multiline, true)),
        None
    );

    let over_cmd = approval_request(&"a".repeat(APPROVAL_COMMAND_MAX_CHARS + 1), "ok");
    assert!(
        approval_refusal_reason(&over_cmd, &format_approval_card_text(&over_cmd, true))
            .expect("command over limit must be refused")
            .contains("1800-character")
    );

    let utf8_ok = approval_request(&"é".repeat(APPROVAL_COMMAND_MAX_CHARS), "ok");
    assert_eq!(
        approval_refusal_reason(&utf8_ok, &format_approval_card_text(&utf8_ok, true)),
        None
    );

    let utf8_over = approval_request(&"é".repeat(APPROVAL_COMMAND_MAX_CHARS + 1), "ok");
    assert!(
        approval_refusal_reason(&utf8_over, &format_approval_card_text(&utf8_over, true))
            .expect("multi-byte command over limit must be refused")
            .contains("1800-character")
    );

    let over_desc = approval_request(
        "rm -rf /tmp/x",
        &"d".repeat(APPROVAL_DESCRIPTION_MAX_CHARS + 1),
    );
    assert!(
        approval_refusal_reason(&over_desc, &format_approval_card_text(&over_desc, true))
            .expect("description over limit must be refused")
            .contains("1200-character")
    );
}

#[test]
fn rendered_byte_length_enforces_4096_boundary() {
    let base = format_approval_card_text(&approval_request("", "ok"), true);
    let emoji_count = (MAX_MESSAGE_LENGTH - base.len()) / 4;
    let pad = (MAX_MESSAGE_LENGTH - base.len()) % 4;
    let exact_cmd = format!("{}{}", "🦀".repeat(emoji_count), "x".repeat(pad));
    let exact = approval_request(&exact_cmd, "ok");
    let exact_text = format_approval_card_text(&exact, true);
    assert_eq!(exact_text.len(), MAX_MESSAGE_LENGTH);
    assert_eq!(approval_refusal_reason(&exact, &exact_text), None);

    let over = approval_request(&format!("{exact_cmd}y"), "ok");
    let over_text = format_approval_card_text(&over, true);
    assert_eq!(over_text.len(), MAX_MESSAGE_LENGTH + 1);
    assert!(approval_refusal_reason(&over, &over_text)
        .expect("UTF-8 byte overflow must be refused")
        .contains("4096-character"));
}

#[test]
fn rendered_markdown_escape_length_enforces_4096_boundary() {
    let cmd = "a".repeat(APPROVAL_COMMAND_MAX_CHARS);
    let plain_desc = "b".repeat(APPROVAL_DESCRIPTION_MAX_CHARS);
    let plain = format_approval_card_text(&approval_request(&cmd, &plain_desc), true);
    let escaped_needed = MAX_MESSAGE_LENGTH - to_telegram_markdown_v2(&plain).chars().count();

    let exact_desc = format!(
        "{}{}",
        "_".repeat(escaped_needed),
        "b".repeat(APPROVAL_DESCRIPTION_MAX_CHARS - escaped_needed)
    );
    let exact = approval_request(&cmd, &exact_desc);
    let exact_text = format_approval_card_text(&exact, true);
    assert_eq!(
        to_telegram_markdown_v2(&exact_text).chars().count(),
        MAX_MESSAGE_LENGTH
    );
    assert_eq!(approval_refusal_reason(&exact, &exact_text), None);

    let over_desc = format!(
        "{}{}",
        "_".repeat(escaped_needed + 1),
        "b".repeat(APPROVAL_DESCRIPTION_MAX_CHARS - escaped_needed - 1)
    );
    let over = approval_request(&cmd, &over_desc);
    let over_text = format_approval_card_text(&over, true);
    assert_eq!(
        to_telegram_markdown_v2(&over_text).chars().count(),
        MAX_MESSAGE_LENGTH + 1
    );
    assert!(approval_refusal_reason(&over, &over_text)
        .expect("MarkdownV2 escape overflow must be refused")
        .contains("4096-character"));
}

#[test]
fn control_bidi_and_invisible_chars_are_refused_and_escaped() {
    for sample in [
        "echo a\0b",
        "echo a\rb",
        "echo \x1b[31mred",
        "echo \u{0085}next",
        "echo \u{061c}alm",
        "echo a\u{200b}b",
        "echo a\u{2028}b",
        "echo \u{202e}gnp.sh",
        "echo \u{2066}iso",
        "echo \u{feff}bom",
        "echo \u{e0041}tag",
    ] {
        let req = approval_request(sample, "clean");
        assert!(
            approval_refusal_reason(&req, &format_approval_card_text(&req, true))
                .expect("unsafe command char must be refused")
                .contains("control or invisible"),
            "sample {sample:?} should be refused"
        );
    }

    let bad_desc = approval_request("echo clean", "reason\u{202e}hidden");
    assert!(
        approval_refusal_reason(&bad_desc, &format_approval_card_text(&bad_desc, true))
            .expect("unsafe description char must be refused")
            .contains("control or invisible")
    );

    let preview = sanitize_approval_preview(&format!("a\u{202e}\x1b{}", "é".repeat(300)));
    assert!(!preview.contains('\u{202e}') && !preview.contains('\x1b'));
    assert!(preview.contains("\\u{202e}") && preview.contains("\\u{1b}"));
    assert_eq!(preview.chars().count(), APPROVAL_REFUSAL_PREVIEW_CHARS);
    assert!(preview.ends_with("..."));
}

#[test]
fn markdown_escape_chars_chat_ids_and_callback_helpers() {
    for req in [
        approval_request("echo `id`", "clean"),
        approval_request("echo a\\b", "clean"),
        approval_request("echo clean", "see `cmd`"),
        approval_request("echo clean", "path\\x"),
    ] {
        let reason = approval_refusal_reason(&req, &format_approval_card_text(&req, true));
        assert!(reason.expect("refused").contains("MarkdownV2"));
    }

    for (raw, expected) in [
        ("123", Some(123)),
        ("123:77", Some(123)),
        ("-100500", Some(-100500)),
        ("0", None),
        ("0:7", None),
        ("@fixture_channel", None),
    ] {
        assert_eq!(parse_numeric_approval_chat_id(raw), expected);
    }

    for (chat, from, expected) in [
        (Some(123), 1, Some(123)),
        (Some(-100500), 1, Some(-100500)),
        (Some(0), 1, None),
        (None, 42, Some(42)),
        (None, 0, None),
        (None, -100500, None),
    ] {
        assert_eq!(
            callback_tap_chat(&callback_query("id", "d", chat, from)),
            expected
        );
    }

    assert_eq!(
        approval_callback_answer(0, ApprovalChoice::Once),
        "Approval expired: this command is no longer waiting"
    );
    assert_eq!(approval_callback_answer(1, ApprovalChoice::Deny), "Denied");
    assert_eq!(
        approval_callback_answer(1, ApprovalChoice::Once),
        "Approved"
    );
}

#[tokio::test]
async fn truncated_command_refuses_buttons_and_auto_denies_pending_approval() {
    let server = MockServer::start().await;
    mount_send_message_ok(&server, 91).await;
    let adapter = adapter_for_server(server.uri(), true, "first");

    let session = "telegram-truncation-auto-deny";
    approval::clear_session(session);
    let (tx, rx) = std::sync::mpsc::channel();
    approval::register_gateway_notify(session, move |req| {
        tx.send(req).expect("notify channel send");
    });
    let long_cmd = format!("rm -rf /tmp/{}", "x".repeat(APPROVAL_COMMAND_MAX_CHARS));
    let guard = spawn_blocking_guard(session, long_cmd);
    let pending = rx.recv_timeout(Duration::from_secs(5)).expect("pending");
    let before_counter = adapter.approval_counter.load(Ordering::SeqCst);

    let sent_ids = adapter
        .send_approval_request("123:77", &pending, Some(42), None)
        .await
        .expect("refusal notice sent");
    assert_eq!(sent_ids, vec![91]);
    assert_eq!(
        adapter.approval_counter.load(Ordering::SeqCst),
        before_counter
    );
    assert!(adapter.approval_state.lock().expect("lock").is_empty());

    let result = guard.join().expect("guard thread finishes immediately");
    assert!(!result.approved && !result.user_approved);

    let body = last_send_message_body(&server).await;
    assert_eq!(body["chat_id"], "123");
    assert_eq!(body["message_thread_id"], 77);
    assert_eq!(body["reply_to_message_id"], 42);
    assert_eq!(body["disable_web_page_preview"], true);
    assert!(body.get("reply_markup").is_none() && body.get("parse_mode").is_none());
    let text = body["text"].as_str().expect("notice text");
    assert!(text.contains("1800-character") && !text.contains("/approve"));
    approval::unregister_gateway_notify(session);
    approval::clear_session(session);
}

#[tokio::test]
async fn truncated_username_and_zero_chat_id_fail_closed_without_rich_text() {
    let server = MockServer::start().await;
    mount_send_message_ok(&server, 92).await;
    let adapter = adapter_for_server(server.uri(), false, "off");

    let req = approval_request(
        &format!("echo $$ \u{202e}{}", "z".repeat(APPROVAL_COMMAND_MAX_CHARS)),
        "dangerous",
    );
    let ids = adapter
        .send_approval_request("@fixture_channel", &req, Some(55), Some(88))
        .await
        .expect("plain refusal notice sent");
    assert_eq!(ids, vec![92]);

    let body = last_send_message_body(&server).await;
    assert_eq!(body["chat_id"], "@fixture_channel");
    assert_eq!(body["message_thread_id"], 88);
    assert!(body.get("reply_to_message_id").is_none());
    assert!(body.get("disable_web_page_preview").is_none());
    assert!(body.get("reply_markup").is_none() && body.get("parse_mode").is_none());
    let text = body["text"].as_str().expect("notice text");
    assert!(!text.contains("/approve") && !text.contains('\u{202e}') && text.contains("\\u{202e}"));

    let short = approval_request("rm -rf /tmp/zero-chat", "fixture");
    let before = adapter.approval_counter.load(Ordering::SeqCst);
    adapter
        .send_approval_request("0", &short, None, None)
        .await
        .expect("zero chat notice sent");
    assert_eq!(adapter.approval_counter.load(Ordering::SeqCst), before);
    assert!(last_send_message_body(&server)
        .await
        .get("reply_markup")
        .is_none());
}

#[tokio::test]
async fn plain_notice_reports_missing_message_result_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": null,
            "description": "no payload returned"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": null
        })))
        .mount(&server)
        .await;

    let adapter = adapter_for_server(server.uri(), false, "first");
    let over = approval_request(&"a".repeat(APPROVAL_COMMAND_MAX_CHARS + 1), "desc");

    let first_err = adapter
        .send_approval_request("123", &over, None, None)
        .await
        .expect_err("null result with description must error");
    assert!(first_err.to_string().contains("no payload returned"));

    let second_err = adapter
        .send_approval_request("123", &over, None, None)
        .await
        .expect_err("null result without description must error");
    assert!(second_err
        .to_string()
        .contains("sendMessage returned no message"));
}

#[tokio::test]
async fn failed_interactive_send_rolls_back_and_exact_utf8_card_succeeds() {
    let fail_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/sendMessage"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&fail_server)
        .await;
    let fail_adapter = adapter_for_server(fail_server.uri(), false, "first");
    let short = approval_request("rm -rf /tmp/rollback", "fixture");
    let failed_card = fail_adapter.approval_counter.load(Ordering::SeqCst);
    assert!(fail_adapter
        .send_approval_request("123", &short, None, None)
        .await
        .is_err());
    assert!(!fail_adapter
        .approval_state
        .lock()
        .expect("lock")
        .contains_key(&failed_card));

    let ok_server = MockServer::start().await;
    mount_send_message_ok(&ok_server, 99).await;
    let ok_adapter = adapter_for_server(ok_server.uri(), false, "first");
    let exact_utf8 = "é".repeat(APPROVAL_COMMAND_MAX_CHARS);
    let ok_req = approval_request(&exact_utf8, "boundary ok");
    let card = ok_adapter.approval_counter.load(Ordering::SeqCst);
    let ids = ok_adapter
        .send_approval_request("123", &ok_req, None, None)
        .await
        .expect("exact 1800 multi-byte command sends interactive card");
    assert_eq!(ids, vec![99]);
    assert!(ok_adapter
        .approval_state
        .lock()
        .expect("lock")
        .contains_key(&card));
    let body = last_send_message_body(&ok_server).await;
    assert!(body.get("reply_markup").is_some());
    assert!(body["text"].as_str().expect("text").contains(&exact_utf8));
}

#[tokio::test]
async fn forged_callbacks_leave_group_card_pending() {
    let server = MockServer::start().await;
    mount_send_message_ok(&server, 101).await;
    Mock::given(method("POST"))
        .and(path("/answerCallbackQuery"))
        .and(body_partial_json(serde_json::json!({
            "text": "Approval already resolved",
            "show_alert": true
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": true, "result": true })),
        )
        .expect(2)
        .mount(&server)
        .await;

    let adapter = adapter_for_server(server.uri(), false, "first");
    let req = approval_request("rm -rf /tmp/group-forge", "fixture");
    let card = adapter.approval_counter.load(Ordering::SeqCst);
    adapter
        .send_approval_request("-100500", &req, None, None)
        .await
        .expect("group card sent");
    let data = format!("approval:once:{card}");
    for forged in [
        callback_query("cb-neg-from", &data, None, -100500),
        callback_query("cb-zero-chat", &data, Some(0), 42),
    ] {
        assert!(adapter
            .handle_approval_callback(&forged)
            .await
            .expect("handled"));
    }
    assert!(adapter
        .approval_state
        .lock()
        .expect("lock")
        .contains_key(&card));
}

#[tokio::test]
async fn poisoned_approval_state_returns_platform_error() {
    let poisoned = Arc::new(adapter_for_server(
        "http://127.0.0.1:1".to_string(),
        false,
        "first",
    ));
    let poison_ref = Arc::clone(&poisoned);
    let _ = std::thread::spawn(move || {
        let _guard = poison_ref.approval_state.lock().expect("lock to poison");
        panic!("intentional mutex poison");
    })
    .join();
    let req = approval_request("rm -rf /tmp/poison", "fixture");
    let err = poisoned
        .send_approval_request("123", &req, None, None)
        .await
        .expect_err("poisoned approval state must return Platform error");
    assert!(matches!(err, GatewayError::Platform(msg) if msg.contains("poisoned")));
}
