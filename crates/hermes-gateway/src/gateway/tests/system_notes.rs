use super::super::compress_fencing::setup_fencing_gateway;
use super::*;
use hermes_agent::agent_loop::{AgentConfig, AgentLoop, ToolRegistry};
use hermes_agent::session_persistence::{persist_gateway_result, SessionPersistence};
use hermes_core::{AgentError, LlmProvider, LlmResponse, StreamChunk, ToolSchema};
use std::sync::Weak;

type SeenNotes = Arc<Mutex<Vec<(Vec<String>, bool)>>>;

/// Records each turn's notes and whether runtime hints came with them. The turn
/// that says 'fail' queues another note, then fails.
fn recording_handler(seen: SeenNotes, gateway: Weak<Gateway>, key: String) -> MessageHandler {
    Arc::new(move |messages| {
        let (hints, notes): (Vec<String>, Vec<String>) = messages
            .iter()
            .filter(|m| m.role == MessageRole::System)
            .filter_map(|m| m.content.clone())
            .partition(|s| s.starts_with("[gateway_runtime]"));
        seen.lock().unwrap().push((notes, !hints.is_empty()));
        let fail = messages
            .iter()
            .rfind(|m| m.role == MessageRole::User)
            .and_then(|m| m.content.as_deref())
            == Some("fail");
        let (gateway, key) = (gateway.clone(), key.clone());
        Box::pin(async move {
            if !fail {
                return Ok("reply".into());
            }
            let gateway = gateway.upgrade().unwrap();
            let mut states = gateway.runtime_state.write().await;
            let state = states.entry(key).or_default();
            state.pending_system_notes.push("queued since".into());
            Err(GatewayError::Platform("fixture failure".into()))
        })
    })
}

#[tokio::test]
async fn each_handler_kind_gets_a_note_once_even_after_a_failed_turn() {
    for streaming_enabled in [false, true] {
        for contextual in [false, true] {
            let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
            let key = sessions.compose_session_key("test", "chat1", "user1");
            let mut dm = DmManager::with_pair_behavior();
            dm.authorize_user("user1");
            let gateway = Arc::new(Gateway::new(
                sessions,
                dm,
                GatewayConfig {
                    streaming_enabled,
                    ..GatewayConfig::default()
                },
            ));
            gateway
                .register_adapter(
                    "test",
                    Arc::new(TestAdapter {
                        messages: Arc::default(),
                    }),
                )
                .await;
            gateway.runtime_state.write().await.insert(
                key.clone(),
                SessionRuntimeState {
                    pending_system_notes: vec!["skills reloaded".into()],
                    model: Some("fixture".into()),
                    ..SessionRuntimeState::default()
                },
            );

            let seen = SeenNotes::default();
            let handler = recording_handler(seen.clone(), Arc::downgrade(&gateway), key);
            match (streaming_enabled, contextual) {
                (false, false) => gateway.set_message_handler(handler).await,
                (true, false) => {
                    gateway
                        .set_streaming_handler(Arc::new(move |m, _| handler(m)))
                        .await
                }
                (false, true) => {
                    gateway
                        .set_message_handler_with_context(Arc::new(move |m, _| handler(m)))
                        .await
                }
                (true, true) => {
                    gateway
                        .set_streaming_handler_with_context(Arc::new(move |m, _, _| handler(m)))
                        .await
                }
            }
            let _ = gateway.route_message(&test_incoming("fail")).await;
            for text in ["first", "second"] {
                gateway.route_message(&test_incoming(text)).await.unwrap();
            }
            let hints = !contextual;
            assert_eq!(
                seen.lock().unwrap().as_slice(),
                [
                    (vec!["skills reloaded".to_string()], hints),
                    (vec!["skills reloaded".into(), "queued since".into()], hints),
                    (vec![], hints),
                ],
                "streaming={streaming_enabled}, contextual={contextual}"
            );
        }
    }
}

#[tokio::test]
async fn a_turn_with_no_handler_leaves_the_notes_queued() {
    let (gateway, sessions, _) = setup_fencing_gateway("queue").await;
    let key = sessions.compose_session_key("test", "chat1", "user1");
    let mut states = gateway.runtime_state.write().await;
    let state = states.entry(key.clone()).or_default();
    state.pending_system_notes.push("kept".into());
    drop(states);

    let error = gateway
        .route_message(&test_incoming("question"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, GatewayError::Platform(message) if message == "No message handler configured")
    );
    assert_eq!(
        gateway.runtime_state.read().await[&key].pending_system_notes,
        ["kept"]
    );
}

#[tokio::test]
async fn a_non_streaming_empty_reply_is_still_sent() {
    let (gateway, _, sent) = setup_fencing_gateway("queue").await;
    gateway
        .set_message_handler(Arc::new(|_| Box::pin(async { Ok(String::new()) })))
        .await;
    gateway
        .route_message(&test_incoming("question"))
        .await
        .unwrap();
    assert!(sent
        .lock()
        .unwrap()
        .contains(&("chat1".to_string(), String::new())));
}

#[tokio::test]
async fn a_late_turn_from_before_a_reset_leaves_the_replacement_notes_queued() {
    let (gateway, sessions, _) = setup_fencing_gateway("queue").await;
    let key = sessions.compose_session_key("test", "chat1", "user1");
    let incoming = test_incoming("question");
    let old = sessions
        .admit_session("test", "chat1", "user1", None)
        .await
        .unwrap();
    let stale = gateway
        .build_runtime_context(&incoming, &key, None, &old.generation)
        .await;
    let reset = sessions
        .reset_session_for_command("test", "chat1", "user1", None)
        .await
        .unwrap();
    gateway
        .runtime_state
        .write()
        .await
        .entry(key.clone())
        .or_default()
        .pending_system_notes
        .push("replacement".into());
    let mut notes = Vec::new();
    assert!(gateway
        .handler_messages(vec![], &stale, false, &mut notes)
        .await
        .is_empty());
    assert!(notes.is_empty());

    let current = gateway
        .build_runtime_context(&incoming, &key, None, &reset.replacement_generation)
        .await;
    assert_eq!(
        gateway
            .handler_messages(vec![], &current, false, &mut notes)
            .await,
        [Message::system("replacement")]
    );
    assert_eq!(notes, ["replacement"]);
    assert!(gateway
        .handler_messages(vec![], &current, false, &mut notes)
        .await
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn taking_notes_does_not_hold_runtime_state_whilst_waiting_for_sessions() {
    let (gateway, sessions, _) = setup_fencing_gateway("queue").await;
    let key = sessions.compose_session_key("test", "chat1", "user1");
    let admitted = sessions
        .admit_session("test", "chat1", "user1", None)
        .await
        .unwrap();
    let context = gateway
        .build_runtime_context(&test_incoming("question"), &key, None, &admitted.generation)
        .await;
    let mut states = gateway.runtime_state.write().await;
    let state = states.entry(key.clone()).or_default();
    state.pending_system_notes.push("note".into());
    drop(states);

    // Hold the sessions lock until released.
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let writer = {
        let (sessions, key) = (sessions.clone(), key.clone());
        tokio::spawn(async move {
            sessions
                .update_turn_messages(&key, &admitted.generation, move |_| {
                    held_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                })
                .await
        })
    };
    held_rx.await.unwrap();
    let taker = {
        let gateway = gateway.clone();
        tokio::spawn(async move { gateway.take_system_notes(&context).await })
    };
    let readable = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !gateway.runtime_state.read().await[&key]
            .pending_system_notes
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    release_tx.send(()).unwrap();
    readable.expect("runtime state stays readable whilst a turn waits for the sessions lock");
    assert_eq!(taker.await.unwrap(), ["note"]);
    writer.await.unwrap().unwrap();
}

const AGENT_NOTE: &str = "[fixture] skills were reloaded";

/// Records every request the agent sends.
struct RecordingProvider(Arc<Mutex<Vec<Vec<Message>>>>);

#[async_trait::async_trait]
impl LlmProvider for RecordingProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        _: &[ToolSchema],
        _: Option<u32>,
        _: Option<f64>,
        _: Option<&str>,
        _: Option<&serde_json::Value>,
    ) -> Result<LlmResponse, AgentError> {
        self.0.lock().unwrap().push(messages.to_vec());
        Ok(LlmResponse {
            message: Message::assistant("done"),
            usage: None,
            model: "fixture".into(),
            finish_reason: Some("stop".into()),
        })
    }

    fn chat_completion_stream(
        &self,
        _: &[Message],
        _: &[ToolSchema],
        _: Option<u32>,
        _: Option<f64>,
        _: Option<&str>,
        _: Option<&serde_json::Value>,
    ) -> futures::stream::BoxStream<'static, Result<StreamChunk, AgentError>> {
        Box::pin(futures::stream::empty())
    }
}

fn mentions_note(request: &[Message]) -> bool {
    request
        .iter()
        .any(|m| m.content.as_deref().is_some_and(|c| c.contains(AGENT_NOTE)))
}

fn asks(request: &[Message], text: &str) -> bool {
    request
        .iter()
        .any(|m| m.role == MessageRole::User && m.content.as_deref() == Some(text))
}

#[tokio::test]
async fn an_agent_gets_a_note_for_one_turn_and_never_saves_it_as_its_prompt() {
    let home = tempfile::tempdir().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (gateway, sessions, _) = setup_fencing_gateway("queue").await;
    let key = sessions.compose_session_key("test", "chat1", "user1");
    let (home_path, recorded) = (home.path().to_path_buf(), requests.clone());
    gateway
        .set_message_handler_with_context(Arc::new(move |messages, ctx| {
            let home = home_path.clone();
            let provider = Arc::new(RecordingProvider(recorded.clone()));
            Box::pin(async move {
                // As the gateway command runs a turn: resume the saved prompt, run, save.
                let mut config = AgentConfig {
                    session_id: Some(ctx.session_key.clone()),
                    hermes_home: Some(home.to_string_lossy().into_owned()),
                    code_index_enabled: false,
                    skip_context_files: true,
                    skip_memory: true,
                    quiet_mode: true,
                    ..AgentConfig::default()
                };
                AgentLoop::hydrate_stored_system_prompt_from_hermes_home(&mut config, &home)
                    .unwrap();
                let agent = AgentLoop::new(config, Arc::new(ToolRegistry::new()), provider);
                let result = agent.run(messages, None).await.unwrap();
                persist_gateway_result(
                    home.to_str(),
                    &ctx.session_key,
                    &result,
                    "fixture",
                    &ctx.platform,
                );
                Ok("done".into())
            })
        }))
        .await;
    gateway
        .runtime_state
        .write()
        .await
        .entry(key.clone())
        .or_default()
        .pending_system_notes
        .push(AGENT_NOTE.into());

    for text in ["first", "second"] {
        gateway.route_message(&test_incoming(text)).await.unwrap();
    }

    let saved = SessionPersistence::new(home.path())
        .get_system_prompt(&key)
        .unwrap()
        .unwrap();
    assert!(!saved.contains(AGENT_NOTE), "{saved}");
    let requests = requests.lock().unwrap();
    let (second, first): (Vec<_>, Vec<_>) = requests.iter().partition(|r| asks(r, "second"));
    assert!(first.iter().any(|r| mentions_note(r)));
    assert!(!second.is_empty());
    assert!(!second.iter().any(|r| mentions_note(r)));
}
