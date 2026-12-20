//! A loopback model that stalls a streaming answer until the test releases it.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{body::Body, routing::post, Json, Router};
use futures::{stream, StreamExt};
use serde_json::{json, Value};
use tokio::sync::Notify;

pub const PROMPT: &str = "Cedar lantern 8129";
pub const PREFIX: &str = "Fictional lighthouse";
pub const ANSWER: &str = "Fictional lighthouse complete";

#[derive(Default)]
pub struct Model {
    initial: AtomicUsize,
    continuations: AtomicUsize,
    pub release: Notify,
}

impl Model {
    pub async fn serve(home: &Path, tool: bool) -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        std::fs::write(
            home.join("config.yaml"),
            format!(
                "model:\n  default: mock-model\n  provider: mock\nproviders:\n  mock:\n    \
                 api: http://{addr}/v1\n    name: Mock\n    api_mode: chat_completions\n    \
                 key_env: DESKTOP_CLIENT_TEST_KEY\n    models:\n      mock-model: {{}}\n"
            ),
        )
        .unwrap();
        let model = Arc::new(Self::default());
        let server = Arc::clone(&model);
        let workdir = home.to_owned();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let model = Arc::clone(&server);
                let workdir = workdir.clone();
                async move {
                    let reply = model.reply(&body["messages"], workdir, tool);
                    ([("content-type", "text/event-stream")], reply)
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        model
    }

    fn reply(self: Arc<Self>, messages: &Value, workdir: PathBuf, tool: bool) -> Body {
        let messages = messages.as_array().unwrap();
        assert!(messages
            .iter()
            .any(|m| m["role"] == "user" && m["content"].to_string().contains(PROMPT)));
        if messages
            .iter()
            .any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_marker")
        {
            self.continuations.fetch_add(1, Ordering::SeqCst);
        } else {
            self.initial.fetch_add(1, Ordering::SeqCst);
            if tool {
                let args = json!({"command":"echo marker-8129 >> effect.txt","workdir":workdir});
                let call = json!({"tool_calls":[{"index":0,"id":"call_marker","type":"function",
                    "function":{"name":"terminal","arguments":args.to_string()}}]});
                return Body::from(chunk(call, None) + &finish("tool_calls"));
            }
        }
        let prefix =
            stream::once(async { Ok::<_, std::io::Error>(chunk(json!({"content":PREFIX}), None)) });
        let suffix = stream::once(async move {
            self.release.notified().await;
            Ok::<_, std::io::Error>(chunk(json!({"content":" complete"}), None) + &finish("stop"))
        });
        Body::from_stream(prefix.chain(suffix))
    }

    pub fn counts(&self, home: &Path) -> (usize, usize, usize) {
        let bytes = std::fs::read(home.join("effect.txt")).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes).replace('\0', "");
        (
            self.initial.load(Ordering::SeqCst),
            self.continuations.load(Ordering::SeqCst),
            text.matches("marker-8129").count(),
        )
    }
}

fn chunk(delta: Value, reason: Option<&str>) -> String {
    let wire = json!({
        "id":"c","model":"mock-model","object":"chat.completion.chunk",
        "choices":[{"index":0,"delta":delta,"finish_reason":reason}]
    });
    format!("data: {wire}\n\n")
}

fn finish(reason: &str) -> String {
    chunk(json!({}), Some(reason)) + "data: [DONE]\n\n"
}
