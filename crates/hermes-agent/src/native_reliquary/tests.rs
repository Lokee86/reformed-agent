use super::{capture, enroll, profile::Profile, Caller};
use crate::{
    agent_loop::{AgentConfig, AgentLoop, ToolRegistry},
    session_persistence::SessionPersistence,
};
use futures::{
    stream::{self, BoxStream},
    StreamExt,
};
use hermes_core::{AgentError, LlmProvider, LlmResponse, Message, StreamChunk, ToolSchema};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct ScriptedChat {
    requests: Mutex<Vec<(Vec<Message>, Vec<ToolSchema>)>>,
    first_tool: Option<&'static str>,
}

#[async_trait::async_trait]
impl LlmProvider for ScriptedChat {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        let mut requests = self.requests.lock().unwrap();
        let (message, finish_reason) =
            if let Some(tool) = self.first_tool.filter(|_| requests.is_empty()) {
                (
                    Message::assistant_with_tool_calls(
                        None,
                        vec![hermes_core::ToolCall {
                            id: "fixture-context".into(),
                            function: hermes_core::FunctionCall {
                                name: tool.into(),
                                arguments: json!({"question": "Quasar packet flag"}).to_string(),
                            },
                            extra_content: None,
                        }],
                    ),
                    "tool_calls",
                )
            } else {
                (Message::assistant("The fixture gate is open."), "stop")
            };
        requests.push((messages.to_vec(), tools.to_vec()));
        Ok(LlmResponse {
            message,
            usage: None,
            model: "fixture".into(),
            finish_reason: Some(finish_reason.into()),
        })
    }

    fn chat_completion_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        let mut requests = self.requests.lock().unwrap();
        let (delta, reason) = if let Some(name) = self.first_tool.filter(|_| requests.is_empty()) {
            (
                hermes_core::StreamDelta {
                    content: None,
                    tool_calls: Some(vec![hermes_core::ToolCallDelta {
                        index: 0,
                        id: Some("fixture-context".into()),
                        function: Some(hermes_core::FunctionCallDelta {
                            name: Some(name.into()),
                            arguments: Some(json!({"question": "Quasar packet flag"}).to_string()),
                        }),
                    }]),
                    extra: None,
                },
                "tool_calls",
            )
        } else {
            (
                hermes_core::StreamDelta {
                    content: Some("The fixture gate is open.".into()),
                    tool_calls: None,
                    extra: None,
                },
                "stop",
            )
        };
        requests.push((messages.to_vec(), tools.to_vec()));
        stream::iter([Ok(StreamChunk {
            delta: Some(delta),
            finish_reason: Some(reason.into()),
            usage: None,
        })])
        .boxed()
    }
}

#[tokio::test]
async fn native_reliquary_saves_and_withdraws_copied_turns() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .expect("mount enrolled pair")
        .unwrap();
    let provider = Arc::new(ScriptedChat::default());
    let config = AgentConfig {
        hermes_home: Some(home.to_string_lossy().into_owned()),
        session_id: Some("disposable-session".into()),
        model: "fixture".into(),
        skip_context_files: true,
        ..Default::default()
    };
    let agent = AgentLoop::new(config, Arc::new(ToolRegistry::new()), provider.clone())
        .with_native_reliquary_caller(Caller::Local);
    let persistence = SessionPersistence::new(home);
    let prompt = Message::user("The fixture gate uses a red key.");
    let first = agent.run(vec![prompt], None).await.unwrap();
    assert!(
        first.finished_naturally,
        "unfinished scripted turn {:?}",
        first.messages
    );
    let event = first.native_memory.as_ref().unwrap_or_else(|| {
        panic!(
            "foreground native binding missing: {:?}, first request tools: {:?}",
            first.messages,
            provider.requests.lock().unwrap()[0].1
        );
    });
    let owners = profile.admit(&Caller::Local).unwrap();
    assert_eq!(event.rel, owners.rel.as_bytes());
    assert_eq!(event.phy, owners.phy.as_bytes());
    {
        let requests = provider.requests.lock().unwrap();
        assert!(requests[0]
            .1
            .iter()
            .any(|tool| tool.name == "memory_context_retrieval"));
        assert!(!requests[0].1.iter().any(|tool| tool.name == "archive_read"));
    }
    persistence
        .persist_agent_result("disposable-session", &first, Some("fixture"), Some("cli"))
        .unwrap();
    let db = capture::connection(home).unwrap();
    let staged_id = || {
        db.query_row(
            "SELECT import_id FROM reliquary_capture_events WHERE event = ?1",
            [&event.turn],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap()
    };
    capture::drain(&profile).unwrap();
    let import = staged_id().expect("durable Core import id");
    assert_eq!(
        owners
            .instance
            .native_import_status(owners.rel, &import)
            .unwrap()
            .unwrap()
            .state,
        reliquary_memory::NativeImportState::Completed
    );
    drop(owners);
    drop(profile);
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .unwrap()
        .unwrap();
    capture::drain(&profile).unwrap();
    assert_eq!(staged_id().as_deref(), Some(import.as_str()));
    let owners = profile.admit(&Caller::Local).unwrap();
    assert_eq!(event.rel, owners.rel.as_bytes());
    assert_eq!(event.phy, owners.phy.as_bytes());

    let second = agent
        .run_stream(vec![Message::user("A second synthetic turn.")], None, None)
        .await
        .unwrap();
    assert!(second.native_memory.is_some());
    let undo = persistence
        .rewind_active_user_turns("disposable-session", 1)
        .unwrap();
    assert!(undo.is_some());
    capture::drain(&profile).unwrap();
    let (removed, applied): (bool, bool) = db
        .query_row(
            "SELECT
            (SELECT terminal FROM reliquary_capture_events WHERE event = ?1),
            EXISTS(SELECT 1 FROM reliquary_capture_events WHERE is_removal = 1 AND complete = 1)",
            [&event.turn],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(removed && applied);
}

use reliquary_memory::{
    ConfiguredRuntime, EmbeddingEndpoint, EmbeddingEndpointError, EmbeddingNormalization,
    GeneralEndpoint, GeneralEndpointError, HostedEmbeddingInputSemantics, HostedInferenceIdentity,
    SwitchboardEmbeddingMode,
};

struct CoreScript;

impl GeneralEndpoint for CoreScript {
    fn model(&self) -> &str {
        "scripted-core"
    }

    fn complete_json(
        &self,
        _: &str,
        text: &str,
        stage: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        let input: Value = serde_json::from_str(text).unwrap();
        let response = match stage {
            "insomnia_authority_disposition_ledger" => {
                let turns = schema["properties"]["turns"]["required"]
                    .as_array()
                    .unwrap();
                let entries: serde_json::Map<_, _> = turns
                    .iter()
                    .map(|id| {
                        (
                            id.as_str().unwrap().to_owned(),
                            json!([{
                                "disposition": "omit", "authority_kind": "none", "category": "none",
                                "type": "none", "lifecycle": "none", "proposition": "",
                                "authority_source_node_id": "", "grounding_source_node_id": "",
                                "reason": "ordinary synthetic exchange"
                            }]),
                        )
                    })
                    .collect();
                json!({"turns": entries, "evidence_requests": []})
            }
            "decision_response" => {
                let choices = input["state"]["candidates"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                json!({"version": 1, "approved": choices.iter().map(|c| &c["memory"]).collect::<Vec<_>>()})
            }
            "memory_context_step" | "memory_context_response" => {
                let rows = input["lookups"].as_array().unwrap();
                if rows.is_empty() {
                    json!({"action": "look_up", "lookups": [
                        {"tool": "search_memories", "value": "Quasar packet flag", "time_basis": null}
                    ], "memories": [], "gaps": [], "check_current": false})
                } else {
                    let ids: Vec<_> = rows
                        .iter()
                        .filter_map(|row| row["evidence"].as_array())
                        .flatten()
                        .filter(|row| row["kind"] == "memory")
                        .map(|row| row["reference"].clone())
                        .collect();
                    assert!(!ids.is_empty(), "scripted Context received no Memories");
                    if stage == "memory_context_response" {
                        json!({
                            "claims": [{"text": "Quasar sets the outbound packet flag.", "references": ids}],
                            "gaps": [], "follow_up": []
                        })
                    } else {
                        json!({"action": "declare", "lookups": [], "memories": ids,
                            "gaps": [], "check_current": false})
                    }
                }
            }
            _ => {
                return Err(GeneralEndpointError::InvalidResponse(
                    "unexpected scripted phase",
                ))
            }
        };
        Ok(response)
    }
}

impl EmbeddingEndpoint for CoreScript {
    fn model(&self) -> Option<&str> {
        Some("scripted-embedding")
    }
    fn dimensions(&self) -> u32 {
        2
    }
    fn normalization(&self) -> EmbeddingNormalization {
        EmbeddingNormalization::L2
    }
    fn supports_bounded_embedding(&self) -> bool {
        true
    }

    fn embed(
        &self,
        _: SwitchboardEmbeddingMode,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        Ok(vec![vec![1.0, 0.0]; texts.len()])
    }

    fn embed_bounded(
        &self,
        mode: SwitchboardEmbeddingMode,
        texts: &[String],
        max_bytes: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        assert!(texts.len() <= max_bytes / (2 * std::mem::size_of::<f32>()));
        self.embed(mode, texts)
    }
}

fn runtime() -> Arc<ConfiguredRuntime> {
    let endpoint = Arc::new(CoreScript);
    Arc::new(
        ConfiguredRuntime::hosted(
            endpoint.clone(),
            endpoint,
            HostedInferenceIdentity::new(
                "fixture",
                "scripted-core",
                "fixture",
                "scripted-embedding",
                2,
                HostedEmbeddingInputSemantics::Shared,
                EmbeddingNormalization::L2,
            )
            .unwrap(),
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn native_reliquary_projects_only_current_turn_context_to_the_model() {
    check_delivery("memory_context_retrieval", true, false).await;
    check_delivery("memory_context_retrieval", true, true).await;
}

#[tokio::test]
async fn native_reliquary_direct_recall_confirms_the_scoped_result() {
    check_delivery("memory_recall", false, false).await;
}

async fn check_delivery(tool: &'static str, context: bool, streaming: bool) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let rel = home.join("fixture.rel");
    let phy = home.join("fixture.phy");
    std::fs::write(&rel, include_bytes!("fixtures/context.rel")).unwrap();
    std::fs::write(&phy, include_bytes!("fixtures/context.phy")).unwrap();
    enroll(home, Some(rel), Some(phy)).unwrap();
    let registry = home.join("reliquary.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    saved["memory_context_enabled"] = json!(context);
    std::fs::write(registry, serde_json::to_vec(&saved).unwrap()).unwrap();
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .unwrap()
        .unwrap();
    let provider = Arc::new(ScriptedChat {
        first_tool: Some(tool),
        ..Default::default()
    });
    let agent = AgentLoop::new(
        AgentConfig {
            hermes_home: Some(home.to_string_lossy().into_owned()),
            session_id: Some("context-session".into()),
            model: "fixture".into(),
            skip_context_files: true,
            ..Default::default()
        },
        Arc::new(ToolRegistry::new()),
        provider.clone(),
    )
    .with_native_reliquary_caller(Caller::Local);
    let messages = vec![Message::user("Which bit does Quasar set?")];
    let result = if streaming {
        agent.run_stream(messages, None, None).await.unwrap()
    } else {
        agent.run(messages, None).await.unwrap()
    };
    assert!(result.finished_naturally);
    {
        let requests = provider.requests.lock().unwrap();
        assert!(!requests[0].1.iter().any(|tool| tool.name == "archive_read"));
        assert_eq!(
            requests[1].1.iter().any(|tool| tool.name == "archive_read"),
            context,
            "{:?}",
            requests[1]
                .0
                .iter()
                .filter(|message| message.role == hermes_core::MessageRole::Tool)
                .map(|message| &message.content)
                .collect::<Vec<_>>()
        );
        assert!(
            requests[1].0.iter().any(|message| {
                message.role == hermes_core::MessageRole::Tool
                    && message.content.as_deref().is_some_and(|text| {
                        text.contains("outbound packet flag") || text.contains("packet bit")
                    })
            }),
            "{:?}",
            requests[1]
                .0
                .iter()
                .filter(|message| message.role == hermes_core::MessageRole::Tool)
                .map(|message| &message.content)
                .collect::<Vec<_>>()
        );
    }
    let db = capture::connection(home).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM reliquary_model_receipts WHERE received = 1 AND applied = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1
    );
    drop(profile);
}
