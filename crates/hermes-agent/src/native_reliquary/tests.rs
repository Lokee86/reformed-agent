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

#[derive(Clone, Copy, Default)]
enum Reply {
    #[default]
    Chat,
    Stream,
    Empty,
    EmptyDelta,
    UsageOnly,
    Interrupted,
    Stalled,
    Failed,
}

#[derive(Default)]
struct ScriptedChat {
    requests: Mutex<Vec<(Vec<Message>, Vec<ToolSchema>)>>,
    first_tool: Option<&'static str>,
    reply: Reply,
    interrupt: crate::InterruptController,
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
                                arguments: if tool == "create_memory" {
                                    json!({"scope": "phy"}).to_string()
                                } else {
                                    json!({"question": "Quasar packet flag"}).to_string()
                                },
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
        if !requests.is_empty() && !matches!(self.reply, Reply::Stream | Reply::Chat) {
            requests.push((messages.to_vec(), tools.to_vec()));
            return match self.reply {
                Reply::UsageOnly | Reply::EmptyDelta => stream::iter([Ok(StreamChunk {
                    delta: matches!(self.reply, Reply::EmptyDelta).then(|| {
                        hermes_core::StreamDelta {
                            content: Some(String::new()),
                            tool_calls: None,
                            extra: Some(json!({"role": "assistant"})),
                        }
                    }),
                    finish_reason: None,
                    usage: Some(Default::default()),
                })])
                .boxed(),
                Reply::Interrupted => {
                    self.interrupt.interrupt(None);
                    stream::pending().boxed()
                }
                Reply::Stalled => stream::pending().boxed(),
                Reply::Failed => {
                    stream::iter([Err(AgentError::LlmApi("fixture stream refused".into()))]).boxed()
                }
                _ => stream::empty().boxed(),
            };
        }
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

mod enrollment;
mod lifecycle;
mod storage;
mod withdrawal;

use reliquary_memory::{
    ConfiguredRuntime, EmbeddingEndpoint, EmbeddingEndpointError, EmbeddingNormalization,
    GeneralEndpoint, GeneralEndpointError, HostedEmbeddingInputSemantics, HostedInferenceIdentity,
    SwitchboardEmbeddingMode,
};

#[derive(Default)]
struct CoreScript {
    retained_node: Mutex<Option<String>>,
    disable_on_embed: Mutex<Option<std::path::PathBuf>>,
    refuse_import: std::sync::atomic::AtomicBool,
}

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
                if self
                    .refuse_import
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    return Err(GeneralEndpointError::HttpStatus(403));
                }
                let source = input["explicit_retention"]["source_node_id"]
                    .as_str()
                    .map(str::to_owned);
                if let Some(node) = &source {
                    *self.retained_node.lock().unwrap() = Some(node.clone());
                }
                let turns = schema["properties"]["turns"]["required"]
                    .as_array()
                    .unwrap();
                let entries: serde_json::Map<_, _> = turns
                    .iter()
                    .map(|id| {
                        let id = id.as_str().unwrap();
                        let row = if Some(id) == source.as_deref() {
                            json!([{
                                "disposition": "retain", "authority_kind": "retention",
                                "category": "preference", "type": "communication",
                                "lifecycle": "current", "proposition": "I prefer concise answers.",
                                "authority_source_node_id": "", "grounding_source_node_id": "",
                                "reason": "explicit user request"
                            }])
                        } else {
                            json!([{
                                "disposition": "omit", "authority_kind": "none", "category": "none",
                                "type": "none", "lifecycle": "none", "proposition": "",
                                "authority_source_node_id": "", "grounding_source_node_id": "",
                                "reason": "ordinary synthetic exchange"
                            }])
                        };
                        (id.to_owned(), row)
                    })
                    .collect();
                json!({"turns": entries, "evidence_requests": []})
            }
            "insomnia_memory_ownership" => json!({"ownership": {"g000":"user"}}),
            "insomnia_memory_wording" => json!({"candidates": [{
                "authority_kind": "retention", "category": "preference", "memory_type": "communication",
                "temporal_status": "current", "ownership": "user", "title": "Concise answers",
                "content": "The user prefers concise answers.",
                "source_node_id": self.retained_node.lock().unwrap().clone().unwrap(),
                "source_quote": "Remember that I prefer concise answers.",
                "authority_source": null, "grounding_source": null, "routing_mentions": [],
            }]}),
            "insomnia_memory_entity_mentions" => {
                let rows: serde_json::Map<_, _> = schema["properties"]["memories"]["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|key| {
                        (
                            key.as_str().unwrap().to_owned(),
                            json!({"entity_mentions":[]}),
                        )
                    })
                    .collect();
                json!({"memories":rows})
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
        if let Some(marker) = self.disable_on_embed.lock().unwrap().take() {
            std::fs::write(marker, []).unwrap();
        }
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

pub(super) fn runtime() -> Arc<ConfiguredRuntime> {
    scripted_runtime(Arc::new(CoreScript::default()))
}

fn scripted_runtime(endpoint: Arc<CoreScript>) -> Arc<ConfiguredRuntime> {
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
    check_delivery("memory_context_retrieval", true, Reply::Chat).await;
    check_delivery("memory_context_retrieval", true, Reply::Stream).await;
}

#[tokio::test]
async fn native_reliquary_direct_recall_confirms_the_scoped_result() {
    check_delivery("memory_recall", false, Reply::Chat).await;
    check_delivery("memory_recall", false, Reply::Stream).await;
}

#[tokio::test]
async fn native_reliquary_empty_stream_rejects_receipt() {
    check_delivery("memory_recall", false, Reply::Empty).await;
}

#[tokio::test]
async fn native_reliquary_empty_delta_rejects_receipt() {
    check_delivery("memory_recall", false, Reply::EmptyDelta).await;
}

#[tokio::test]
async fn native_reliquary_usage_only_stream_rejects_receipt() {
    check_delivery("memory_context_retrieval", true, Reply::UsageOnly).await;
}

#[tokio::test]
async fn native_reliquary_interrupted_stream_rejects_receipt() {
    check_delivery("memory_recall", false, Reply::Interrupted).await;
}

#[tokio::test]
async fn native_reliquary_stream_error_before_content_rejects_receipt() {
    check_delivery("memory_recall", false, Reply::Failed).await;
}

#[tokio::test(start_paused = true)]
async fn native_reliquary_stalled_stream_rejects_receipt() {
    check_delivery("memory_context_retrieval", true, Reply::Stalled).await;
}

async fn check_delivery(tool: &'static str, context: bool, reply: Reply) {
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
        reply,
        ..Default::default()
    });
    let agent = AgentLoop::with_interrupt(
        AgentConfig {
            hermes_home: Some(home.to_string_lossy().into_owned()),
            session_id: Some("context-session".into()),
            model: "fixture".into(),
            skip_context_files: true,
            max_turns: 3,
            empty_content_max_retries: 0,
            stream_max_lifetime: matches!(reply, Reply::Stalled).then_some(2.0),
            ..Default::default()
        },
        Arc::new(ToolRegistry::new()),
        provider.clone(),
        provider.interrupt.clone(),
    )
    .with_native_reliquary_caller(Caller::Local);
    let messages = vec![Message::user("Which bit does Quasar set?")];
    let result = if matches!(reply, Reply::Chat) {
        agent.run(messages, None).await
    } else {
        agent
            .run_stream(messages, None, Some(Box::new(|_| {})))
            .await
    };
    if !matches!(reply, Reply::Chat | Reply::Stream) {
        assert!(provider.requests.lock().unwrap().len() >= 2);
        if matches!(reply, Reply::Stalled) {
            assert!(matches!(result, Err(AgentError::Timeout(_))));
        }
        let db = capture::connection(home).unwrap();
        let receipts: (i64, i64) = db
            .query_row(
                "SELECT COUNT(*), COUNT(*) FILTER (WHERE received = 0 AND applied = 0)
                 FROM reliquary_model_receipts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(receipts, (1, 1));
        return;
    }
    assert!(result.unwrap().finished_naturally);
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
