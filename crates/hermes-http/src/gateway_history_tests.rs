use super::*;
use hermes_core::{LlmResponse, ToolSchema};

struct Fixture;

fn needs_tool(messages: &[Message]) -> bool {
    !messages
        .iter()
        .any(|m| m.tool_call_id.as_deref() == Some("fixture-call"))
}

#[async_trait::async_trait]
impl LlmProvider for Fixture {
    async fn chat_completion(
        &self,
        messages: &[Message],
        _: &[ToolSchema],
        _: Option<u32>,
        _: Option<f64>,
        _: Option<&str>,
        _: Option<&serde_json::Value>,
    ) -> Result<LlmResponse, AgentError> {
        let first = needs_tool(messages);
        let message = if first {
            Message::assistant_with_tool_calls(
                None,
                vec![hermes_core::ToolCall {
                    id: "fixture-call".into(),
                    function: hermes_core::FunctionCall {
                        name: "fixture_lookup".into(),
                        arguments: "{}".into(),
                    },
                    extra_content: None,
                }],
            )
        } else {
            Message::assistant("done")
        };
        Ok(LlmResponse {
            message,
            usage: None,
            model: "fixture".into(),
            finish_reason: Some(if first { "tool_calls" } else { "stop" }.into()),
        })
    }

    fn chat_completion_stream(
        &self,
        messages: &[Message],
        _: &[ToolSchema],
        _: Option<u32>,
        _: Option<f64>,
        _: Option<&str>,
        _: Option<&serde_json::Value>,
    ) -> futures::stream::BoxStream<'static, Result<StreamChunk, AgentError>> {
        let first = needs_tool(messages);
        Box::pin(futures::stream::iter([Ok(StreamChunk {
            delta: Some(hermes_core::StreamDelta {
                content: (!first).then(|| "done".into()),
                tool_calls: first.then(|| {
                    vec![hermes_core::ToolCallDelta {
                        index: 0,
                        id: Some("fixture-call".into()),
                        function: Some(hermes_core::FunctionCallDelta {
                            name: Some("fixture_lookup".into()),
                            arguments: Some("{}".into()),
                        }),
                    }]
                }),
                extra: None,
            }),
            finish_reason: Some(if first { "tool_calls" } else { "stop" }.into()),
            usage: None,
        })]))
    }
}

#[tokio::test]
async fn both_handlers_save_the_selected_model_and_count_only_completed_steps() {
    let home = tempfile::tempdir().unwrap();
    let model = "ollama:fixture";
    let config = GatewayConfig {
        model: Some(model.into()),
        home_dir: Some(home.path().to_string_lossy().into_owned()),
        fallback_models: vec![model.into()],
        ..Default::default()
    };
    let mut completed = hermes_telemetry::snapshot().llm_requests_total;
    for stream in [false, true] {
        for fallback in [false, true] {
            let ctx = GatewayRuntimeContext {
                session_key: format!("http:fixture-{stream}-{fallback}"),
                platform: HTTP_PLATFORM.into(),
                model: fallback.then(|| "missing-fixture:unavailable".into()),
                ..Default::default()
            };
            let mut tools = AgentToolRegistry::new();
            tools.register(
                "fixture_lookup",
                ToolSchema::new(
                    "fixture_lookup",
                    "Return a fixture",
                    hermes_core::JsonSchema::new("object"),
                ),
                Arc::new(|_| Ok("found".into())),
            );
            let mut agent = build_agent_for_gateway_context(&config, &ctx, Arc::new(tools));
            agent.llm_provider = Arc::new(Fixture);
            assert_eq!(agent.config.model, model);
            assert!(finish_gateway_run(
                &config,
                &ctx,
                &agent,
                Err(AgentError::Io("fixture".into()))
            )
            .is_err());
            assert_eq!(hermes_telemetry::snapshot().llm_requests_total, completed);
            let messages = vec![Message::user("respond")];
            let result = if stream {
                agent
                    .run_stream(messages, None, Some(Box::new(|_| {})))
                    .await
            } else {
                agent.run(messages, None).await
            };
            assert_eq!(
                finish_gateway_run(&config, &ctx, &agent, result).unwrap(),
                "done"
            );
            completed += 2;
            assert_eq!(hermes_telemetry::snapshot().llm_requests_total, completed);
            let saved = SessionPersistence::new(home.path())
                .get_session_model(&ctx.session_key)
                .unwrap();
            assert_eq!(saved.as_deref(), Some(model));
        }
    }
}
