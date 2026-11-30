#[tokio::test]
async fn test_compact_slash_command_reduces_history() {
    let handler = make_handler();
    let req = AcpRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: "session/new".into(),
        params: Some(json!({"cwd": "."})),
    };
    let resp = handler.handle_request(req).await;
    let session_id = resp.result.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let mut history = Vec::new();
    for i in 0..14 {
        history.push(json!({
            "role": if i % 2 == 0 { "user" } else { "assistant" },
            "content": format!("message {}", i),
        }));
    }
    handler.session_manager.set_history(&session_id, history);

    let req = AcpRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(2)),
        method: "prompt".into(),
        params: Some(json!({
            "session_id": session_id.clone(),
            "text": "/compact",
        })),
    };
    let _ = handler.handle_request(req).await;

    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert!(state.history.len() < 14);
}

#[tokio::test]
async fn compact_preserves_recent_history_and_summarises_earlier_text() {
    let handler = make_handler_with_auth_provider(None);
    let session_id = create_session(&handler).await;
    assert_eq!(
        handler
            .handle_slash_command("/compact", &session_id)
            .as_deref(),
        Some("Conversation is empty (nothing to compact).")
    );
    let policy = json!({"role": "system", "content": "Fixture system policy."});
    handler
        .session_manager
        .set_history(&session_id, vec![policy.clone()]);
    assert_eq!(
        handler
            .handle_slash_command("/compact", &session_id)
            .as_deref(),
        Some("Conversation is already compact (1 messages).")
    );
    let recent: Vec<_> = (1..=6)
        .map(|n| json!({"role": "assistant", "content": format!("Recent fixture {n}.")}))
        .collect();
    let mut history = vec![
        policy.clone(),
        json!({"role": "user", "content": "é".repeat(150)}),
        json!({"role": "assistant", "text": "A reply\nusing the alternative field."}),
        json!({"role": "tool", "content": "       "}),
    ];
    history.extend(recent.iter().cloned());
    handler.session_manager.set_history(&session_id, history);
    assert_eq!(
        handler
            .handle_slash_command("/compact", &session_id)
            .as_deref(),
        Some("Context compacted: 10 -> 8 messages (compressed 4).")
    );
    let state = handler.session_manager.get_session(&session_id).unwrap();
    let summary = &state.history[1];
    assert_eq!(state.history[0], policy);
    assert_eq!(summary["role"], "system");
    assert_eq!(summary["meta"]["compressed_message_count"], 4);
    let text = summary["content"].as_str().unwrap();
    assert!(text.contains(&format!("- user: {}...", "é".repeat(140))));
    assert!(text.contains("- assistant: A reply using the alternative field."));
    assert!(!text.contains("- tool:"));
    assert_eq!(&state.history[2..], recent.as_slice());

    let mut contentless = vec![json!({"role": "tool"}); 3];
    contentless.extend(recent.iter().cloned());
    handler
        .session_manager
        .set_history(&session_id, contentless);
    assert_eq!(
        handler
            .handle_slash_command("/compact", &session_id)
            .as_deref(),
        Some("Context compacted: 9 -> 7 messages (compressed 3).")
    );
    let state = handler.session_manager.get_session(&session_id).unwrap();
    let summary = state.history[0]["content"].as_str().unwrap();
    assert!(summary.contains("(no textual content in compacted segment)"));
    assert_eq!(&state.history[1..], recent.as_slice());
}

#[tokio::test]
async fn test_help_lists_queue_and_steer_slash_commands() {
    let handler = make_handler();
    let session_id = create_session(&handler).await;

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "/help",
            })),
        })
        .await;
    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");

    let events = handler.event_sink.drain_for_session(&session_id);
    let help_text = events
        .iter()
        .filter(|event| matches!(event.kind, AcpEventKind::MessageComplete))
        .filter_map(|event| event.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(help_text.contains("/queue"));
    assert!(help_text.contains("/steer"));
}

#[tokio::test]
async fn test_acp_queue_slash_command_adds_next_turn_without_running_now() {
    let executor = Arc::new(SteeringPromptExecutor::default());
    let handler = make_handler().with_prompt_executor(executor.clone());
    let session_id = create_session(&handler).await;

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "/queue run the tests after this",
            })),
        })
        .await;

    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert_eq!(state.queued_prompts, vec!["run the tests after this"]);
    assert!(state.history.is_empty());
    assert!(executor.runs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn test_acp_prompt_drains_queued_turns_after_current_run() {
    let handler = HermesAcpHandler::new(
        Arc::new(SessionManager::new()),
        Arc::new(EventSink::default()),
        Arc::new(PermissionStore::new()),
    )
    .with_prompt_executor(Arc::new(EchoPromptExecutor));
    let session_id = create_session(&handler).await;
    handler
        .session_manager
        .push_queued_prompt(&session_id, "then run tests");

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "make the change",
            })),
        })
        .await;
    let result = resp.result.unwrap();
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(result["usage"]["inputTokens"], 6);
    assert_eq!(result["usage"]["outputTokens"], 10);

    let state = handler.session_manager.get_session(&session_id).unwrap();
    let user_turns = state
        .history
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .filter_map(|message| message.get("content").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(user_turns, vec!["make the change", "then run tests"]);
    assert!(state.queued_prompts.is_empty());
}

#[tokio::test]
async fn queued_prompts_merge_available_token_usage() {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct UsageExecutor(Mutex<VecDeque<Option<Usage>>>);

    #[async_trait::async_trait]
    impl AcpPromptExecutor for UsageExecutor {
        async fn execute_prompt(
            &self,
            _session: &SessionState,
            user_text: &str,
            _history: &[Value],
        ) -> Result<PromptExecutionOutput, String> {
            let usage = self.0.lock().unwrap().pop_front().expect("fixture usage");
            Ok(PromptExecutionOutput {
                response_text: format!("Recorded {user_text}."),
                usage,
                total_turns: None,
                events: Vec::new(),
                streamed_text: false,
            })
        }
    }

    let usage = [
        None,
        Some((8, 2, None, None)),
        Some((9, 4, Some(2), None)),
        Some((10, 5, None, Some(4))),
        Some((11, 6, Some(3), None)),
        Some((14, 10, Some(5), Some(8))),
    ]
    .map(|counts| {
        counts.map(
            |(input_tokens, output_tokens, thought_tokens, cached_read_tokens)| Usage {
                input_tokens,
                output_tokens,
                total_tokens: input_tokens + output_tokens,
                thought_tokens,
                cached_read_tokens,
            },
        )
    });
    let executor = Arc::new(UsageExecutor(Mutex::new(usage.into())));
    let handler = make_handler().with_prompt_executor(executor);
    let session_id = create_session(&handler).await;
    for prompt in [
        "List the garden stock",
        "Calculate the subtotal",
        "Read the planting dates",
        "Group the entries",
        "Record the summary",
    ] {
        assert!(handler.session_manager.push_queued_prompt(&session_id, prompt));
    }
    let result = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id,
                "text": "Start the stock check",
            })),
        })
        .await
        .result
        .unwrap();
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(
        result["usage"],
        json!({
            "inputTokens": 52,
            "outputTokens": 27,
            "totalTokens": 79,
            "thoughtTokens": 10,
            "cachedReadTokens": 12,
        })
    );
}

#[tokio::test]
async fn failed_prompt_reports_error_and_leaves_later_queue_recoverable() {
    const FAILED_PROMPT: &str = "fail this fixture prompt";
    const FAILURE: &str = "fixture executor failure";
    const REMAINING: &str = "remaining queued fixture";

    struct FailOnePrompt;

    #[async_trait::async_trait]
    impl AcpPromptExecutor for FailOnePrompt {
        async fn execute_prompt(
            &self,
            session: &SessionState,
            text: &str,
            history: &[Value],
        ) -> Result<PromptExecutionOutput, String> {
            if text == FAILED_PROMPT {
                return Err(FAILURE.into());
            }
            EchoPromptExecutor
                .execute_prompt(session, text, history)
                .await
        }
    }

    for fail_queued in [false, true] {
        let handler = make_handler().with_prompt_executor(Arc::new(FailOnePrompt));
        let session = create_session(&handler).await;
        if fail_queued {
            assert!(handler
                .session_manager
                .push_queued_prompt(&session, FAILED_PROMPT));
        }
        assert!(handler
            .session_manager
            .push_queued_prompt(&session, REMAINING));
        let request = |id, text: &str| AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(id)),
            method: "prompt".into(),
            params: Some(json!({"session_id": session, "text": text})),
        };
        let first = if fail_queued {
            "first fixture prompt"
        } else {
            FAILED_PROMPT
        };
        let response = handler.handle_request(request(2, first)).await;
        assert_eq!(response.id, Some(json!(2)));
        assert!(response.result.is_none());
        let error = response.error.unwrap();
        assert_eq!(error.code, -32000);
        assert_eq!(error.message, FAILURE);

        let events = handler.event_sink.drain_for_session(&session);
        let errors: Vec<_> = events
            .iter()
            .filter(|event| event.kind == AcpEventKind::Error)
            .collect();
        let [event] = errors.as_slice() else {
            panic!("expected one error event, received {}", errors.len());
        };
        assert_eq!(event.session_id, session);
        assert_eq!(event.error.as_deref(), Some(FAILURE));
        assert!(event.session_update_params().is_none());

        let state = handler.session_manager.get_session(&session).unwrap();
        assert_eq!(state.phase, SessionPhase::Failed);
        assert!(state.turn_seq.is_none());
        assert_eq!(state.queued_prompts, [REMAINING]);
        assert_eq!(state.history.last().unwrap()["role"], "user");
        assert_eq!(state.history.last().unwrap()["content"], FAILED_PROMPT);
        assert_eq!(state.total_prompt_tokens, if fail_queued { 3 } else { 0 });

        let recovered = handler.handle_request(request(3, "resume fixture")).await;
        assert_eq!(recovered.result.unwrap()["stopReason"], "end_turn");
        let state = handler.session_manager.get_session(&session).unwrap();
        assert_eq!(state.phase, SessionPhase::Idle);
        assert!(state.queued_prompts.is_empty());
        assert_eq!(
            state.history.last().unwrap()["content"],
            format!("executor:{REMAINING}")
        );
    }
}

#[tokio::test]
async fn test_acp_regular_prompt_queues_while_session_is_active() {
    let executor = Arc::new(SteeringPromptExecutor::default());
    let handler = make_handler().with_prompt_executor(executor.clone());
    let session_id = create_session(&handler).await;
    // A turn is running.
    assert!(matches!(
        handler.session_manager.begin_turn(&session_id, None),
        crate::session::TurnStart::Started(_)
    ));

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "follow up after current work",
            })),
        })
        .await;

    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert_eq!(state.queued_prompts, vec!["follow up after current work"]);
    assert!(state.history.is_empty());
    assert!(executor.runs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn test_acp_steer_slash_command_signals_active_executor_and_does_not_queue_it() {
    let executor = Arc::new(SteeringPromptExecutor::default());
    let handler = make_handler().with_prompt_executor(executor.clone());
    let session_id = create_session(&handler).await;
    handler
        .session_manager
        .set_phase(&session_id, SessionPhase::Active);

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "/steer prefer the simpler fix",
            })),
        })
        .await;

    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
    assert_eq!(
        executor.steers.lock().unwrap().as_slice(),
        ["prefer the simpler fix"]
    );
    // The running turn delivers it; queued as well, it would run again as the next turn.
    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert!(state.queued_prompts.is_empty());
    assert!(executor.runs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn test_acp_steer_no_agent_takes_is_queued_behind_the_running_turn() {
    let handler = make_handler();
    let session_id = create_session(&handler).await;
    handler.session_manager.begin_turn(&session_id, None);

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "/steer prefer the simpler fix",
            })),
        })
        .await;

    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert_eq!(state.queued_prompts, vec!["prefer the simpler fix"]);
}

/// Guidance the running turn does not take is a prompt for later, so a slash
/// command in it must not run mid-turn.
#[tokio::test]
async fn test_acp_steer_not_taken_skips_slash_commands_during_a_turn() {
    let handler = make_handler();
    let session_id = create_session(&handler).await;
    let history = vec![json!({"role": "user", "content": "keep me"})];
    handler
        .session_manager
        .set_history(&session_id, history.clone());
    handler.session_manager.begin_turn(&session_id, None);

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "/steer /reset",
            })),
        })
        .await;

    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert_eq!(state.history, history);
    assert_eq!(state.queued_prompts, vec!["/reset"]);
}

#[tokio::test]
async fn test_acp_steer_on_idle_session_runs_as_regular_prompt() {
    let executor = Arc::new(SteeringPromptExecutor::default());
    let handler = make_handler().with_prompt_executor(executor.clone());
    let session_id = create_session(&handler).await;

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "/steer summarize the README",
            })),
        })
        .await;

    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
    assert_eq!(
        executor.runs.lock().unwrap().as_slice(),
        ["summarize the README"]
    );
    assert!(executor.steers.lock().unwrap().is_empty());
    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert!(state.queued_prompts.is_empty());
}

#[tokio::test]
async fn test_acp_steer_after_cancel_replays_interrupted_prompt_with_guidance() {
    let executor = Arc::new(SteeringPromptExecutor::default());
    let handler = make_handler().with_prompt_executor(executor.clone());
    let session_id = create_session(&handler).await;
    handler.session_manager.set_history(
        &session_id,
        vec![json!({"role": "user", "content": "write hi to a text file"})],
    );
    handler
        .session_manager
        .set_phase(&session_id, SessionPhase::Active);

    let cancel = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "session/cancel".into(),
            params: Some(json!({"session_id": session_id.clone()})),
        })
        .await;
    assert_eq!(cancel.result.unwrap()["cancelled"], true);

    let resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(3)),
            method: "prompt".into(),
            params: Some(json!({
                "session_id": session_id.clone(),
                "text": "/steer write HELLO instead",
            })),
        })
        .await;

    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
    assert_eq!(
        executor.runs.lock().unwrap().as_slice(),
        ["write hi to a text file\n\nUser correction/guidance after interrupt: write HELLO instead"]
    );
    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert!(state.interrupted_prompt_text.is_none());
    assert!(state.queued_prompts.is_empty());
}

#[tokio::test]
async fn test_acp_cancel_covers_only_the_prompts_received_before_it() {
    let executor = Arc::new(SteeringPromptExecutor::default());
    let handler = make_handler().with_prompt_executor(executor.clone());
    let session_id = create_session(&handler).await;
    let prompt = |id: u64, text: &str| AcpRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(id)),
        method: "prompt".into(),
        params: Some(json!({"session_id": session_id.clone(), "text": text})),
    };

    // A arrives, then a cancel, then B; the server runs B's task first.
    let a = handler.session_manager.prompt_received(&session_id);
    handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: None,
            method: "session/cancel".into(),
            params: Some(json!({"session_id": session_id.clone()})),
        })
        .await;
    let b = handler.session_manager.prompt_received(&session_id);
    let resp = crate::session::PROMPT_SEQ
        .scope(b, handler.handle_request(prompt(3, "second")))
        .await;
    assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
    let resp = crate::session::PROMPT_SEQ
        .scope(a, handler.handle_request(prompt(2, "first")))
        .await;
    assert_eq!(resp.result.unwrap()["stopReason"], "cancelled");
    assert_eq!(executor.runs.lock().unwrap().as_slice(), ["second"]);
}

#[tokio::test]
async fn test_acp_cancelled_prompt_is_not_queued_into_a_later_running_turn() {
    let executor = Arc::new(SteeringPromptExecutor::default());
    let handler = make_handler().with_prompt_executor(executor.clone());
    let session_id = create_session(&handler).await;

    // A arrives, then a cancel, then B; B's turn starts and is still running
    // when A's task reaches its turn.
    let a = handler.session_manager.prompt_received(&session_id);
    handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: None,
            method: "session/cancel".into(),
            params: Some(json!({"session_id": session_id.clone()})),
        })
        .await;
    let b = handler.session_manager.prompt_received(&session_id);
    assert!(matches!(
        handler.session_manager.begin_turn(&session_id, b),
        crate::session::TurnStart::Started(_)
    ));
    let resp = crate::session::PROMPT_SEQ
        .scope(
            a,
            handler.handle_request(AcpRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(2)),
                method: "prompt".into(),
                params: Some(json!({"session_id": session_id.clone(), "text": "first"})),
            }),
        )
        .await;
    assert_eq!(resp.result.unwrap()["stopReason"], "cancelled");
    let state = handler.session_manager.get_session(&session_id).unwrap();
    assert!(state.queued_prompts.is_empty());
    assert_eq!(state.phase, SessionPhase::Active);
    assert!(executor.runs.lock().unwrap().is_empty());
}

/// Ends the running turn when asked to steer it, as a turn finishing just
/// before the steer reaches it does, and then does not take the steer.
struct TurnEndingSteerExecutor {
    sessions: Arc<SessionManager>,
    fail: bool,
    runs: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl AcpPromptExecutor for TurnEndingSteerExecutor {
    async fn execute_prompt(
        &self,
        _session: &SessionState,
        user_text: &str,
        _history: &[Value],
    ) -> Result<PromptExecutionOutput, String> {
        self.runs.lock().unwrap().push(user_text.to_string());
        Ok(PromptExecutionOutput {
            response_text: format!("ran:{user_text}"),
            usage: None,
            total_turns: Some(1),
            events: Vec::new(),
            streamed_text: false,
        })
    }

    fn steer_prompt(&self, session: &SessionState, _guidance: &str) -> Result<bool, String> {
        let running = session.turn_seq.expect("a turn runs");
        self.sessions
            .next_queued_or_finish(&session.session_id, running, SessionPhase::Idle);
        if self.fail {
            Err("the turn has no controller".into())
        } else {
            Ok(false)
        }
    }
}

/// A steer the running turn misses because it has just ended runs as its own
/// turn. Queued under a second lock, it waited behind the next prompt.
#[tokio::test]
async fn a_steer_the_ending_turn_misses_runs_as_its_own_turn() {
    for fail in [false, true] {
        let sessions = Arc::new(SessionManager::new());
        let executor = Arc::new(TurnEndingSteerExecutor {
            sessions: sessions.clone(),
            fail,
            runs: Default::default(),
        });
        let handler = HermesAcpHandler::new(
            sessions,
            Arc::new(EventSink::default()),
            Arc::new(PermissionStore::new()),
        )
        .with_prompt_executor(executor.clone());
        let session_id = create_session(&handler).await;
        handler.session_manager.begin_turn(&session_id, None);

        let resp = handler
            .handle_request(AcpRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(2)),
                method: "prompt".into(),
                params: Some(json!({
                    "session_id": session_id.clone(),
                    "text": "/steer prefer the simpler fix",
                })),
            })
            .await;

        assert_eq!(resp.result.unwrap()["stopReason"], "end_turn", "fail={fail}");
        assert_eq!(
            executor.runs.lock().unwrap().as_slice(),
            ["prefer the simpler fix"],
            "fail={fail}"
        );
        let state = handler.session_manager.get_session(&session_id).unwrap();
        assert!(state.queued_prompts.is_empty(), "fail={fail}");
    }
}
