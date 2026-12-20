//! Integration tests for gateway workspace project-instruction pinning and
//! restricted / capability-downgraded session exclusion (PR M5).

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{extract::State, response::IntoResponse, routing::post, Json, Router};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

const TOKEN: &str = "0123456789abcdef0123456789abcdef-proj-inst";

async fn start_mock_llm() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(seen): State<Arc<Mutex<Vec<String>>>>, Json(body): Json<Value>| async move {
                    let sys = body["messages"]
                        .as_array()
                        .and_then(|msgs| {
                            msgs.iter()
                                .find(|m| m["role"] == "system")
                                .and_then(|m| m["content"].as_str().map(str::to_owned))
                        })
                        .unwrap_or_default();
                    seen.lock().unwrap().push(sys);
                    let chunk = json!({
                        "id": "chatcmpl-test",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "role": "assistant", "content": "ok" },
                            "finish_reason": Value::Null
                        }]
                    });
                    let last = json!({
                        "id": "chatcmpl-test",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12 }
                    });
                    let sse = format!("data: {chunk}\n\ndata: {last}\n\ndata: [DONE]\n\n");
                    ([("content-type", "text/event-stream")], sse).into_response()
                },
            ),
        )
        .with_state(Arc::clone(&seen));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen)
}

fn write_config(home: &Path, llm_addr: SocketAddr) {
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "model:\n  default: test-model\n  provider: local\nproviders:\n  local:\n    api: http://{llm_addr}/v1\n    name: Local\n    api_mode: chat_completions\n"
        ),
    )
    .unwrap();
}

async fn start_gateway(
    home: &Path,
    workspace: &Path,
    private_launch: bool,
) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let cfg = hermes_config::load_config(home.to_str()).unwrap();
    let mut chat =
        hermes_desktop_gateway::Chat::new(cfg).with_workspace_dir(workspace.to_path_buf());
    if private_launch {
        chat = chat.with_private_launch();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(hermes_desktop_gateway::serve(
        listener,
        TOKEN.to_string(),
        chat,
    ));
    (addr, handle)
}

async fn stop_gateway(home: &Path, handle: tokio::task::JoinHandle<std::io::Result<()>>) {
    handle.abort();
    let _ = handle.await;
    // Upgraded connections outlive the listener. Let them drop the old gateway
    // before the next one tries to take the same home's admissions lock.
    let lock = std::fs::File::options()
        .write(true)
        .open(home.join("desktop_admissions.lock"))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Err(error) = lock.try_lock() {
            assert!(
                matches!(error, std::fs::TryLockError::WouldBlock),
                "{error}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("old gateway still owns admissions after shutdown");
}

async fn rpc_and_wait_turn(addr: SocketAddr, session_id: Option<&str>, prompt: &str) -> String {
    let req = format!("ws://{addr}/api/ws?token={TOKEN}")
        .into_client_request()
        .unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let sid = if let Some(existing) = session_id {
        let resume = json!({"jsonrpc": "2.0", "id": 1, "method": "session.resume", "params": {"session_id": existing}});
        ws.send(Message::Text(resume.to_string().into()))
            .await
            .unwrap();
        loop {
            let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                continue;
            };
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["id"] == 1 {
                assert!(v.get("error").is_none(), "resume failed: {v}");
                break existing.to_owned();
            }
        }
    } else {
        let create = json!({"jsonrpc": "2.0", "id": 1, "method": "session.create", "params": {}});
        ws.send(Message::Text(create.to_string().into()))
            .await
            .unwrap();
        loop {
            let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                continue;
            };
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["id"] == 1 {
                break v["result"]["session_id"].as_str().unwrap().to_owned();
            }
        }
    };

    let submit = json!({"jsonrpc": "2.0", "id": 2, "method": "prompt.submit", "params": {"session_id": sid, "text": prompt}});
    ws.send(Message::Text(submit.to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                continue;
            };
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["id"] == 2 {
                assert!(v.get("error").is_none(), "prompt.submit failed: {v}");
            }
            if v["params"]["type"] == "message.complete" {
                let payload = &v["params"]["payload"];
                assert_eq!(payload["status"], "complete");
                assert_ne!(payload["reply_saved"], false);
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for message.complete");
    sid
}

#[tokio::test]
async fn local_host_read_session_pins_instructions_across_edit_and_restart_while_restricted_excludes(
) {
    let home = tempfile::tempdir().unwrap();
    let ws_tmp = tempfile::tempdir().unwrap();
    let ws = std::fs::canonicalize(ws_tmp.path()).unwrap();
    std::fs::create_dir_all(ws.join(".git").join("objects")).unwrap();
    std::fs::write(ws.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(ws.join("AGENTS.md"), "PINNED_V1_RULE").unwrap();

    let (llm_addr, seen) = start_mock_llm().await;
    write_config(home.path(), llm_addr);

    // 1. Permitted local private-launch gateway (host_read = true): Turn 1 pins V1 rule.
    let (gw1, h1) = start_gateway(home.path(), &ws, true).await;
    let sid = rpc_and_wait_turn(gw1, None, "turn 1").await;
    stop_gateway(home.path(), h1).await;
    {
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].contains("PINNED_V1_RULE"),
            "turn 1 missed pinned rule"
        );
    }

    // 2. Edit AGENTS.md on disk and restart gateway: Turn 2 still uses pinned V1 rule.
    std::fs::write(ws.join("AGENTS.md"), "EDITED_V2_RULE").unwrap();
    let (gw2, h2) = start_gateway(home.path(), &ws, true).await;
    let _ = rpc_and_wait_turn(gw2, Some(&sid), "turn 2").await;
    stop_gateway(home.path(), h2).await;
    {
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(
            prompts[1].contains("PINNED_V1_RULE"),
            "restart lost pinned V1 rule"
        );
        assert!(
            !prompts[1].contains("EDITED_V2_RULE"),
            "restart leaked edited V2 rule"
        );
    }

    // 3. Restricted / capability-downgraded gateway (private_launch = false => host_read = false):
    //    neither a fresh session nor resuming the earlier session injects workspace instructions.
    let (gw_restricted, h3) = start_gateway(home.path(), &ws, false).await;
    let sid_restricted = rpc_and_wait_turn(gw_restricted, None, "restricted fresh").await;
    let _ = rpc_and_wait_turn(gw_restricted, Some(&sid), "restricted downgrade").await;
    stop_gateway(home.path(), h3).await;
    {
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 4);
        assert!(
            !prompts[2].contains("EDITED_V2_RULE"),
            "restricted fresh leaked workspace"
        );
        assert!(
            !prompts[2].contains("PINNED_V1_RULE"),
            "restricted fresh leaked V1"
        );
        assert!(
            !prompts[3].contains("PINNED_V1_RULE"),
            "downgraded connection leaked pinned V1"
        );
        assert!(
            !prompts[3].contains("EDITED_V2_RULE"),
            "downgraded connection leaked V2"
        );
    }

    // 4. Restart as privileged local gateway:
    //    (a) resuming the restricted-creator session still denies workspace instructions;
    //    (b) resuming the earlier privileged session still retains its pinned V1 prompt
    //        (the restricted turn in step 3 did not overwrite `sessions.system_prompt`).
    let (gw_priv_after, h4) = start_gateway(home.path(), &ws, true).await;
    let _ = rpc_and_wait_turn(
        gw_priv_after,
        Some(&sid_restricted),
        "priv resume restricted",
    )
    .await;
    let _ = rpc_and_wait_turn(gw_priv_after, Some(&sid), "priv resume after downgrade").await;
    stop_gateway(home.path(), h4).await;
    {
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 6);
        assert!(
            !prompts[4].contains("EDITED_V2_RULE"),
            "privileged resume of restricted session escalated to V2"
        );
        assert!(
            !prompts[4].contains("PINNED_V1_RULE"),
            "privileged resume of restricted session escalated to V1"
        );
        assert!(
            prompts[5].contains("PINNED_V1_RULE"),
            "restricted turn overwrote privileged session's pinned V1 prompt"
        );
        assert!(
            !prompts[5].contains("EDITED_V2_RULE"),
            "privileged resume after downgrade re-read edited V2 rule"
        );
    }
}
