use super::*;
use hermes_agent::{agent_loop::ToolRegistry, AgentConfig};
use hermes_core::{
    AgentError, AgentResult, LlmProvider, LlmResponse, MessageRole, StreamChunk, StreamDelta,
    ToolSchema,
};

fn serialized_default<T: Default + serde::Serialize>(_field: fn(&AgentResult) -> &T) -> Value {
    serde_json::to_value(T::default()).expect("serialize fixture field")
}

fn result_with_messages(messages: Vec<Message>) -> AgentResult {
    let mut result: AgentResult = serde_json::from_value(json!({
        "messages": [],
        "finished_naturally": true,
        "total_turns": 3,
        "tool_errors": [],
        "usage": serialized_default(|result| &result.usage),
        "final_response": "fixture response",
    }))
    .expect("deserialize agent result fixture");
    result.messages = messages;
    result
}

fn assistant_message(text: &str) -> Message {
    let mut message = Message::user(text.to_owned());
    message.role = MessageRole::Assistant;
    message
}

#[test]
fn compact_summary_truncates_the_latest_assistant_text_by_character() {
    let preview = format!("{}é", "🦀".repeat(1999));
    let answer = format!("{preview}outside the preview");
    let result = result_with_messages(vec![
        Message::user("initial question".to_owned()),
        assistant_message("earlier answer"),
        assistant_message(&answer),
        Message::user("later user message".to_owned()),
    ]);

    let summary = AgentLoopRollout::summarize_result(&result, "unicode-task", false)
        .expect("compact summary");

    assert_eq!(
        summary,
        json!({
            "task_id": "unicode-task",
            "finished_naturally": true,
            "total_turns": 3,
            "message_count": 4,
            "tool_error_count": 0,
            "usage": result.usage,
            "last_assistant_preview": preview,
        })
    );
}

#[test]
fn compact_summary_uses_empty_preview_when_latest_assistant_text_is_absent() {
    let mut contentless_assistant = assistant_message("discarded text");
    contentless_assistant.content = None;

    for messages in [
        vec![Message::user("no assistant reply".to_owned())],
        vec![
            assistant_message("must not fall back to this reply"),
            contentless_assistant,
        ],
    ] {
        let mut result = result_with_messages(messages);
        result.finished_naturally = false;

        let summary = AgentLoopRollout::summarize_result(&result, "no-text-task", false)
            .expect("compact summary without assistant text");

        assert_eq!(summary["last_assistant_preview"], json!(""));
        assert_eq!(summary["finished_naturally"], json!(false));
    }
}

#[test]
fn full_summary_preserves_the_serialized_agent_result() {
    let result = result_with_messages(vec![
        Message::user("question".to_owned()),
        assistant_message(&"answer ".repeat(400)),
    ]);
    let expected = serde_json::to_value(&result).expect("serialize full agent result");

    let summary =
        AgentLoopRollout::summarize_result(&result, "full-state-task", true).expect("full summary");

    assert_eq!(summary, expected);
}

struct FixtureReply {
    refuse: bool,
}

#[async_trait]
impl LlmProvider for FixtureReply {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        let user = messages.last().expect("task instruction");
        assert_eq!(user.role, MessageRole::User);
        assert_eq!(user.content.as_deref(), Some("Summarise the sample."));
        assert!(tools.is_empty());
        if self.refuse {
            return Err(AgentError::AuthFailed(
                "HTTP 401 Unauthorized: fixture key refused".into(),
            ));
        }
        Ok(LlmResponse {
            message: Message::assistant("Sample summary."),
            usage: None,
            model: "fixture-model".into(),
            finish_reason: Some("stop".into()),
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
    ) -> futures::stream::BoxStream<'static, Result<StreamChunk, AgentError>> {
        Box::pin(futures::stream::iter([Ok(StreamChunk {
            delta: Some(StreamDelta {
                content: Some("Sample summary.".into()),
                tool_calls: None,
                extra: None,
            }),
            finish_reason: Some("stop".into()),
            usage: None,
        })]))
    }
}

fn fixture_agent(home: &std::path::Path, reply: FixtureReply) -> Arc<AgentLoop> {
    Arc::new(AgentLoop::new(
        AgentConfig {
            hermes_home: Some(home.to_string_lossy().into_owned()),
            isolated: true,
            skip_memory: true,
            skip_context_files: true,
            code_index_enabled: false,
            lsp_context_enabled: false,
            ..AgentConfig::default()
        },
        Arc::new(ToolRegistry::new()),
        Arc::new(reply),
    ))
}

fn sample_task() -> TaskSpec {
    TaskSpec {
        task_id: "sample-task".into(),
        category: None,
        instruction: "Summarise the sample.".into(),
        context: Value::Null,
        timeout: std::time::Duration::from_secs(5),
    }
}

#[tokio::test]
async fn rollout_passes_the_task_instruction_and_summarizes_both_reply_modes() {
    let home = tempfile::tempdir().expect("temporary agent home");
    let agent = fixture_agent(home.path(), FixtureReply { refuse: false });
    let task = sample_task();

    let summary = tokio::time::timeout(
        task.timeout,
        AgentLoopRollout::new(agent.clone()).execute(&task),
    )
    .await
    .expect("fixture reply within the task timeout")
    .expect("task summary");

    assert_eq!(summary["task_id"], "sample-task");
    assert_eq!(summary["last_assistant_preview"], "Sample summary.");
    assert_eq!(summary["finished_naturally"], true);
    assert_eq!(summary["total_turns"], 1);

    let streamed = tokio::time::timeout(
        task.timeout,
        agent.run_stream(
            vec![Message::user(task.instruction)],
            None,
            Some(Box::new(|_| {})),
        ),
    )
    .await
    .expect("streamed reply within the task timeout")
    .expect("streamed result");
    let streamed_summary =
        AgentLoopRollout::summarize_result(&streamed, &task.task_id, false).expect("task summary");
    assert_eq!(
        streamed_summary["last_assistant_preview"],
        summary["last_assistant_preview"]
    );
    assert_eq!(
        streamed_summary["finished_naturally"],
        summary["finished_naturally"]
    );
    assert_eq!(streamed_summary["total_turns"], summary["total_turns"]);
}

#[tokio::test]
async fn rollout_reports_a_provider_refusal_as_a_task_execution_error() {
    let home = tempfile::tempdir().expect("temporary agent home");
    let agent = fixture_agent(home.path(), FixtureReply { refuse: true });
    let task = sample_task();

    let error = tokio::time::timeout(task.timeout, AgentLoopRollout::new(agent).execute(&task))
        .await
        .expect("refusal within the task timeout")
        .unwrap_err();
    assert!(
        matches!(&error, EvalError::TaskExecution(message) if message.contains("fixture key refused")),
        "{error:?}",
    );
}
