use super::*;
use serde_json::json;
use std::io::Cursor;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use wiremock::matchers::{body_json, body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn adapter_for_fixture(server: &MockServer) -> DingTalkAdapter {
    let mut config = sample_cfg();
    config.openapi_endpoint = server.uri();
    let mut adapter = DingTalkAdapter::new(config).unwrap();
    Arc::get_mut(&mut adapter.inner).unwrap().client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    adapter
}

#[tokio::test]
async fn websocket_ignores_bad_frames_acks_duplicates_and_closes_on_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "ws://{}/fixture?region=local",
        listener.local_addr().unwrap()
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1.0/gateway/connections/open"))
        .and(body_partial_json(json!({
            "clientId": "test_client",
            "clientSecret": "test_secret",
            "subscriptions": [{"type": "CALLBACK", "topic": CHATBOT_TOPIC}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "endpoint": endpoint,
            "ticket": "fixture ticket/&",
        })))
        .expect(1..)
        .mount(&server)
        .await;

    let mut peer = tokio::spawn(async move {
        const REQUEST_LINE: &[u8] =
            b"GET /fixture?region=local&ticket=fixture+ticket%2F%26 HTTP/1.1\r\n";
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request_line = [0; REQUEST_LINE.len()];
        socket.read_exact(&mut request_line).await.unwrap();
        assert_eq!(request_line.as_slice(), REQUEST_LINE);
        // Replay the checked request line so Tungstenite receives the full handshake.
        let (reader, writer) = socket.into_split();
        let socket = tokio::io::join(Cursor::new(request_line).chain(reader), writer);
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        ws.send(WsMessage::Ping(b"fixture-ping".to_vec().into()))
            .await
            .unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            WsMessage::Pong(b"fixture-ping".to_vec().into()),
        );
        ws.send(WsMessage::Text("invalid fixture JSON".into()))
            .await
            .unwrap();
        for message_id in ["first-frame", "second-frame"] {
            let frame = callback_frame_json(message_id, "same-message", "café fixture");
            ws.send(WsMessage::Text(frame.into())).await.unwrap();
            let ack = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let ack: Value = serde_json::from_str(&ack).unwrap();
            assert_eq!(ack["code"], 200);
            assert_eq!(ack["headers"]["messageId"], message_id);
        }
        let disconnect = json!({"type": "SYSTEM", "headers": {"topic": "disconnect"}});
        ws.send(WsMessage::Text(disconnect.to_string().into()))
            .await
            .unwrap();
        assert!(matches!(ws.next().await, Some(Ok(WsMessage::Close(_)))));
    });

    let adapter = adapter_for_fixture(&server);
    let (sender, mut inbound) = mpsc::channel(4);
    adapter.set_inbound_sender(sender).await;
    assert!(!adapter.is_running());
    adapter.start().await.unwrap();
    assert!(adapter.is_running());
    let handshake = tokio::time::timeout(Duration::from_secs(10), &mut peer).await;
    if handshake.is_err() {
        peer.abort();
    }
    adapter.stop().await.unwrap();
    handshake
        .expect("complete loopback DingTalk callback and ACK")
        .expect("WebSocket fixture completed");
    assert!(!adapter.is_running());
    let incoming = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("receive forwarded DingTalk message")
        .expect("inbound channel remains open");
    assert_eq!(incoming.platform, "dingtalk");
    assert_eq!(incoming.chat_id, "conv-1");
    assert_eq!(incoming.user_id, "user-1");
    assert_eq!(incoming.text, "café fixture");
    assert_eq!(incoming.message_id.as_deref(), Some("same-message"));
    assert!(incoming.is_dm);
    assert_eq!(
        adapter.inner.session_webhooks.read().await["conv-1"],
        "https://api.dingtalk.com/v1.0/robot/oapi/inbound/xxx",
    );
    drop(adapter);
    assert!(tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("DingTalk closes its inbound channel after stopping")
        .is_none());
}

#[tokio::test]
async fn stream_open_reports_http_failures_and_invalid_responses() {
    for (status, prefix) in [
        (
            503,
            "DingTalk open_connection HTTP 503 Service Unavailable: fixture response",
        ),
        (200, "DingTalk open_connection json:"),
    ] {
        let server = MockServer::start().await;
        let adapter = adapter_for_fixture(&server);
        Mock::given(method("POST"))
            .and(path("/v1.0/gateway/connections/open"))
            .respond_with(ResponseTemplate::new(status).set_body_string("fixture response"))
            .expect(1)
            .mount(&server)
            .await;

        let error = DingTalkAdapter::open_connection(&adapter.inner)
            .await
            .unwrap_err();
        let GatewayError::ConnectionFailed(reason) = error else {
            panic!("unexpected stream open error: {error}");
        };
        assert!(reason.starts_with(prefix), "{reason}");
    }
}

#[tokio::test]
async fn callback_caches_a_new_session_webhook_at_capacity() {
    let server = MockServer::start().await;
    let adapter = adapter_for_fixture(&server);
    adapter
        .inner
        .session_webhooks
        .write()
        .await
        .extend((0..SESSION_WEBHOOKS_MAX).map(|id| {
            (
                format!("fixture-{id}"),
                "https://fixture.invalid".to_string(),
            )
        }));
    let frame = callback_frame_json("new-session", "new-message", "fixture message");
    let ack = DingTalkAdapter::handle_ws_message(&adapter.inner, &frame)
        .await
        .unwrap()
        .unwrap();
    let ack: Value = serde_json::from_str(&ack).unwrap();
    assert_eq!(ack["headers"]["messageId"], "new-session");
    let webhooks = adapter.inner.session_webhooks.read().await;
    assert_eq!(webhooks.len(), SESSION_WEBHOOKS_MAX);
    assert_eq!(
        webhooks["conv-1"],
        "https://api.dingtalk.com/v1.0/robot/oapi/inbound/xxx"
    );
}

#[tokio::test]
async fn rich_text_callbacks_forward_text_and_preserve_conversation_kind() {
    let config = DingTalkConfig {
        openapi_endpoint: "http://127.0.0.1:1".into(),
        ..sample_cfg()
    };
    let adapter = DingTalkAdapter::new(config).unwrap();
    let (sender, mut inbound) = mpsc::channel(2);
    adapter.set_inbound_sender(sender).await;

    for (frame_id, conversation, kind, chat, message_id, is_dm) in [
        (
            "rich-group",
            "fixture-group",
            "2",
            "fixture-group",
            Some("rich-1"),
            false,
        ),
        ("rich-direct", "", "1", "fixture-user", None, true),
    ] {
        let frame = json!({
            "type": "CALLBACK",
            "headers": {"topic": CHATBOT_TOPIC, "messageId": frame_id},
            "data": {
                "conversationId": conversation,
                "conversationType": kind,
                "senderId": "fixture-user",
                "msgId": message_id,
                "msgtype": "richText",
                "content": {"richText": [{"text": " café"}, {"type": "image"}, {"text": "notes "}]}
            }
        });
        let ack = DingTalkAdapter::handle_ws_message(&adapter.inner, &frame.to_string())
            .await
            .unwrap()
            .expect("acknowledge rich text callback");
        let ack: Value = serde_json::from_str(&ack).unwrap();
        assert_eq!(ack["code"], 200);
        assert_eq!(ack["headers"]["messageId"], frame_id);

        let incoming = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
            .await
            .unwrap()
            .expect("forward rich text callback");
        assert_eq!(incoming.chat_id, chat);
        assert_eq!(incoming.user_id, "fixture-user");
        assert_eq!(incoming.text, "café notes");
        assert_eq!(incoming.message_id.as_deref(), message_id);
        assert_eq!(incoming.is_dm, is_dm);
    }
}

#[tokio::test]
async fn markdown_replies_use_the_cached_session_and_report_http_failures() {
    let server = MockServer::start().await;
    let adapter = adapter_for_fixture(&server);
    assert!(matches!(
        adapter.send_message("fixture", "reply", None).await,
        Err(GatewayError::SendFailed(message)) if message.contains("inbound message required")
    ));

    let reply = |title: &str, text: &str| json!({"msgtype": "markdown", "markdown": {"title": title, "text": text}});
    for (title, text, status) in [
        ("Hermes", "reply", 200),
        ("Attachment", "caption\n\n[local file: sample.txt]", 200),
        (
            "Attachment",
            "\n\n[file](https://example.invalid/sample.txt)",
            200,
        ),
        ("Hermes", "cannot send", 503),
        ("Attachment", "\n\n[local file: unavailable.txt]", 503),
    ] {
        Mock::given(method("POST"))
            .and(path("/session"))
            .and(body_json(reply(title, text)))
            .respond_with(ResponseTemplate::new(status).set_body_string("fixture response"))
            .expect(1)
            .mount(&server)
            .await;
    }
    adapter
        .inner
        .session_webhooks
        .write()
        .await
        .insert("fixture".into(), format!("{}/session", server.uri()));
    adapter
        .send_message("fixture", "reply", Some(ParseMode::Markdown))
        .await
        .unwrap();
    adapter
        .send_file("fixture", "sample.txt", Some("caption"))
        .await
        .unwrap();
    adapter
        .send_file("fixture", "https://example.invalid/sample.txt", None)
        .await
        .unwrap();
    assert!(matches!(
        adapter.send_message("fixture", "cannot send", None).await,
        Err(GatewayError::SendFailed(message))
            if message.contains("503") && message.contains("fixture response")
    ));
    assert!(matches!(
        adapter.send_file("fixture", "unavailable.txt", None).await,
        Err(GatewayError::SendFailed(message))
            if message.contains("503") && message.contains("fixture response")
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 5);
}
