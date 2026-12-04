//! Telegram under the shared adapter conformance suite: a long-poll adapter
//! that splits long text, edits, deletes and reacts.

use serde_json::{json, Value};
use wiremock::{Request, ResponseTemplate};

use super::*;
use crate::conformance::{run, Capabilities, Inbound, Subject};
use crate::platforms::telegram::TelegramConfig;

struct Telegram;

fn update(message: Value) -> Option<GatewayIncomingMessage> {
    let update = serde_json::from_value(json!({"update_id": 1, "message": message})).ok()?;
    TelegramAdapter::parse_update(&update).map(telegram_gateway_message)
}

fn message(message_id: &str, user: &str) -> Value {
    json!({
        "message_id": message_id.parse::<i64>().unwrap_or_default(),
        "date": 0,
        "chat": {"id": 42, "type": "private"},
        "from": {"id": user.parse::<i64>().unwrap_or_default(), "is_bot": false, "first_name": "Fixture"},
    })
}

fn fixture_adapter() -> TelegramAdapter {
    let config: TelegramConfig = serde_json::from_value(json!({
        "token": Telegram::SECRET, "command_menu_enabled": false, "reactions": true
    }))
    .expect("fixture config");
    TelegramAdapter::new(config).expect("fixture adapter")
}

impl Subject for Telegram {
    const PLATFORM: &'static str = "telegram";
    const CHAT: &'static str = "42";
    const SECRET: &'static str = "conformance-telegram-token";

    fn capabilities() -> Capabilities {
        Capabilities {
            max_text_chars: Some(super::super::MAX_MESSAGE_LENGTH),
            native_image_url: true,
            edits: true,
            deletes: true,
            reactions: true,
            inbound: Some(Inbound {
                text: |user, message_id, text| {
                    let mut event = message(message_id, user);
                    event["text"] = json!(text);
                    update(event)
                },
                empty: || update(message("8", "23")),
            }),
        }
    }

    fn adapter(base_url: &str) -> Box<dyn PlatformAdapter> {
        let mut adapter = fixture_adapter();
        // As in production, the token is part of the request URL.
        adapter.api_base = format!("{base_url}/bot{}", Self::SECRET);
        adapter.client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("fixture HTTP client");
        Box::new(adapter)
    }

    fn ok_response(request: &Request) -> ResponseTemplate {
        let path = request.url.path();
        let path = &path[path.rfind('/').unwrap_or(0)..];
        let result = if ["/sendMessage", "/sendPhoto", "/editMessageText"].contains(&path) {
            json!({"message_id": 7, "date": 0, "chat": {"id": 42, "type": "private"}})
        } else {
            json!(true)
        };
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": result}))
    }

    fn error_response(status: u16) -> ResponseTemplate {
        ResponseTemplate::new(status).set_body_json(json!({
            "ok": false,
            "error_code": status,
            "description": "fixture error",
            "parameters": {"retry_after": 0}
        }))
    }

    fn delivered_text(request: &Request) -> Option<String> {
        let body: Value = request.body_json().ok()?;
        body.get("text")?.as_str().map(str::to_string)
    }

    fn delivered_chat(request: &Request) -> Option<String> {
        let body: Value = request.body_json().ok()?;
        body.get("chat_id")?.as_str().map(str::to_string)
    }
}

#[tokio::test]
async fn telegram_meets_the_adapter_conformance_contract() {
    run::<Telegram>(&[]).await;
}

/// The trait cannot observe it, so check here that `stop` wakes the polling
/// loop, which waits on this signal.
#[tokio::test]
async fn telegram_stop_signals_the_polling_loop() {
    let adapter = fixture_adapter();
    adapter.stop().await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        adapter.stop_signal.notified(),
    )
    .await
    .expect("stop wakes the polling loop");
}
