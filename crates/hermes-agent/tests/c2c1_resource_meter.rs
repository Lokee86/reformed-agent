//! C2C-1 TurnResourceMeter accounting, formatting and runtime integration tests.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use hermes_agent::agent_loop::{AgentConfig, AgentLoop, HarnessPresentationProfile, ToolRegistry};
use hermes_agent::resource_meter::TurnResourceMeter;
use hermes_core::{
    AgentError, LlmProvider, LlmResponse, Message, MessageRole, StreamChunk, ToolSchema, UsageStats,
};
use serde_json::Value;

#[test]
fn turn_resource_meter_tracks_tokens_tools_duration_and_formats_cleanly() {
    let mut meter = TurnResourceMeter::new();
    assert_eq!(meter.format_if_enabled(false), None);
    assert_eq!(meter.total_tokens(), 0);

    meter.record_tokens(1200, 350, 0);
    meter.record_tool_call();
    meter.set_elapsed(Duration::from_millis(1400));
    assert_eq!(meter.total_tokens(), 1550);
    assert_eq!(
        meter.format_if_enabled(true).as_deref(),
        Some("[meter] 1200 in / 350 out | 1 tool | 1.4s")
    );

    meter.record_tokens(1000, 50, 800);
    meter.record_tool_call();
    assert_eq!(meter.total_tokens(), 2600);
    assert_eq!(
        meter.format_if_enabled(true).as_deref(),
        Some("[meter] 2200 in / 400 out (800 cached) | 2 tools | 1.4s")
    );

    // Cached tokens exceeding input tokens are clamped to input tokens.
    let mut clamped = TurnResourceMeter::new();
    clamped.record_tokens(100, 25, 999);
    assert_eq!(clamped.cached_tokens, 100);
    assert_eq!(clamped.total_tokens(), 125);

    // Dotted minor + YYYY-MM-DD canonical suffix exercises both dot-tail and date branches.
    assert_eq!(
        HarnessPresentationProfile::Auto.resolve_prompt_profile(
            "openai/gpt-5.4-2026-01-01",
            hermes_config::PromptProfile::Standard
        ),
        hermes_config::PromptProfile::Minimal
    );
}

struct CapturingProvider {
    captured_system: Arc<Mutex<Vec<String>>>,
    usage: UsageStats,
}

#[async_trait]
impl LlmProvider for CapturingProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        if let Some(sys) = messages
            .iter()
            .find(|m| m.role == MessageRole::System)
            .and_then(|m| m.content.clone())
        {
            self.captured_system.lock().unwrap().push(sys);
        }
        Ok(LlmResponse {
            message: Message::assistant("done"),
            finish_reason: Some("stop".into()),
            model: model.unwrap_or("test-model").to_string(),
            usage: Some(self.usage.clone()),
        })
    }

    fn chat_completion_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        Box::pin(futures::stream::empty())
    }
}

#[tokio::test]
async fn agent_loop_wires_harness_profile_and_resets_turn_resource_meter() {
    let run_once = |model: &'static str,
                    profile: HarnessPresentationProfile,
                    meter_enabled: bool,
                    prompt_tokens: u64,
                    cache_read_tokens: u64| async move {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CapturingProvider {
            captured_system: Arc::clone(&captured),
            usage: UsageStats {
                prompt_tokens,
                completion_tokens: 40,
                total_tokens: prompt_tokens + 40,
                cache_read_tokens,
                ..Default::default()
            },
        });
        let config = AgentConfig {
            model: model.to_string(),
            harness_profile: profile,
            turn_resource_meter: meter_enabled,
            quiet_mode: true,
            ..AgentConfig::default()
        };
        let agent = AgentLoop::new(config, Arc::new(ToolRegistry::new()), provider);
        agent.run(vec![Message::user("hello")], None).await.unwrap();
        let sys = captured.lock().unwrap().pop().unwrap_or_default();
        (sys, agent.last_turn_meter(), agent.format_last_turn_meter())
    };

    // Same-model Full vs Thin comparison avoids confounding model differences.
    let (full_sys, full_meter, full_fmt) = run_once(
        "anthropic/claude-opus-4.6",
        HarnessPresentationProfile::Full,
        false,
        500,
        100,
    )
    .await;
    let (thin_sys, thin_meter, thin_fmt) = run_once(
        "anthropic/claude-opus-4.6",
        HarnessPresentationProfile::Thin,
        true,
        300,
        200,
    )
    .await;
    assert_eq!(full_meter.unwrap().input_tokens, 500);
    assert_eq!(full_fmt, None);
    assert!(
        thin_sys.len() < full_sys.len(),
        "Thin harness profile must produce shorter H1 minimal system prompt for the same model"
    );
    assert_eq!(thin_meter.unwrap().cached_tokens, 200);
    assert!(thin_fmt.unwrap().contains("300 in / 40 out (200 cached)"));

    let (auto_frontier_sys, _, _) = run_once(
        "anthropic/claude-opus-4.6",
        HarnessPresentationProfile::Auto,
        false,
        250,
        0,
    )
    .await;
    let (auto_local_sys, _, _) = run_once(
        "ollama/gpt-5-custom",
        HarnessPresentationProfile::Auto,
        false,
        250,
        0,
    )
    .await;
    assert!(auto_frontier_sys.len() < auto_local_sys.len());

    // Consecutive runs on the SAME AgentLoop must reset TurnResourceMeter per run
    // (no accumulation across runs).
    let captured = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(CapturingProvider {
        captured_system: Arc::clone(&captured),
        usage: UsageStats {
            prompt_tokens: 120,
            completion_tokens: 30,
            total_tokens: 150,
            cache_read_tokens: 20,
            ..Default::default()
        },
    });
    let config = AgentConfig {
        model: "anthropic/claude-opus-4.6".to_string(),
        harness_profile: HarnessPresentationProfile::Thin,
        turn_resource_meter: true,
        quiet_mode: true,
        ..AgentConfig::default()
    };
    let agent = AgentLoop::new(config, Arc::new(ToolRegistry::new()), provider);
    agent.run(vec![Message::user("run 1")], None).await.unwrap();
    let m1 = agent.last_turn_meter().unwrap();
    assert_eq!(m1.input_tokens, 120);
    assert_eq!(m1.output_tokens, 30);

    agent.run(vec![Message::user("run 2")], None).await.unwrap();
    let m2 = agent.last_turn_meter().unwrap();
    assert_eq!(
        m2.input_tokens, 120,
        "meter must reset per run rather than accumulating across runs"
    );
    assert_eq!(m2.output_tokens, 30);
    assert_eq!(m2.cached_tokens, 20);
}

struct SequenceProvider {
    responses: Arc<Mutex<std::collections::VecDeque<LlmResponse>>>,
}

#[async_trait]
impl LlmProvider for SequenceProvider {
    async fn chat_completion(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| LlmResponse {
                message: Message::assistant("fallback"),
                finish_reason: Some("stop".into()),
                model: "test-model".into(),
                usage: None,
            });
        Ok(next)
    }

    fn chat_completion_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        Box::pin(futures::stream::empty())
    }
}

#[tokio::test]
async fn turn_resource_meter_excludes_rejected_tool_calls_in_agent_loop() {
    use hermes_core::{FunctionCall, JsonSchema, ToolCall};
    use std::collections::VecDeque;

    let mut registry = ToolRegistry::new();
    registry.register(
        "dummy_tool",
        ToolSchema {
            name: "dummy_tool".into(),
            description: "dummy".into(),
            parameters: JsonSchema::new("object"),
        },
        Arc::new(|_| Ok("ok".into())),
    );
    let registry = Arc::new(registry);

    let invalid_name_msg = Message::assistant_with_tool_calls(
        None,
        vec![ToolCall {
            id: "call_bad_name".into(),
            function: FunctionCall {
                name: "nonexistent_tool".into(),
                arguments: "{}".into(),
            },
            extra_content: None,
        }],
    );
    let invalid_json_msg = Message::assistant_with_tool_calls(
        None,
        vec![ToolCall {
            id: "call_bad_json".into(),
            function: FunctionCall {
                name: "dummy_tool".into(),
                arguments: r#"{"value":1e999}"#.into(),
            },
            extra_content: None,
        }],
    );
    let valid_call_msg = Message::assistant_with_tool_calls(
        None,
        vec![ToolCall {
            id: "call_valid".into(),
            function: FunctionCall {
                name: "dummy_tool".into(),
                arguments: "{}".into(),
            },
            extra_content: None,
        }],
    );
    let final_msg = Message::assistant("recovered");

    let provider = Arc::new(SequenceProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([
            LlmResponse {
                message: invalid_name_msg,
                finish_reason: Some("tool_calls".into()),
                model: "anthropic/claude-opus-4.6".into(),
                usage: None,
            },
            LlmResponse {
                message: invalid_json_msg,
                finish_reason: Some("tool_calls".into()),
                model: "anthropic/claude-opus-4.6".into(),
                usage: None,
            },
            LlmResponse {
                message: valid_call_msg,
                finish_reason: Some("tool_calls".into()),
                model: "anthropic/claude-opus-4.6".into(),
                usage: None,
            },
            LlmResponse {
                message: final_msg,
                finish_reason: Some("stop".into()),
                model: "anthropic/claude-opus-4.6".into(),
                usage: None,
            },
        ]))),
    });

    let config = AgentConfig {
        model: "anthropic/claude-opus-4.6".to_string(),
        harness_profile: HarnessPresentationProfile::Thin,
        turn_resource_meter: true,
        quiet_mode: true,
        ..AgentConfig::default()
    };
    let agent = AgentLoop::new(config, registry, provider);
    agent
        .run(
            vec![Message::user("trigger rejected and valid calls")],
            None,
        )
        .await
        .unwrap();

    let meter = agent.last_turn_meter().expect("turn meter recorded");
    assert_eq!(
        meter.tool_calls, 1,
        "only the 1 validated tool call should be counted (invalid-name and invalid-json calls excluded)"
    );
}
