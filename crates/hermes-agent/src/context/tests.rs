#[cfg(test)]
mod tests {
    use super::*;
    use hermes_core::{FunctionCall, ToolCall};

    #[test]
    fn test_add_and_get_messages() {
        let mut cm = ContextManager::new(10_000);
        cm.add_message(Message::system("You are helpful"));
        cm.add_message(Message::user("Hello"));

        assert_eq!(cm.len(), 2);
        assert_eq!(cm.get_messages()[0].role, MessageRole::System);
        assert_eq!(cm.get_messages()[1].role, MessageRole::User);
    }

    #[test]
    fn test_reset() {
        let mut cm = ContextManager::new(10_000);
        cm.add_message(Message::user("Hello"));
        assert!(!cm.is_empty());

        cm.reset();
        assert!(cm.is_empty());
    }

    #[test]
    fn test_truncate_preserves_system_messages() {
        let mut cm = ContextManager::new(10_000);
        cm.add_message(Message::system("System prompt"));

        for i in 0..50 {
            cm.add_message(Message::assistant(format!("Response {i}")));
        }
        cm.add_message(Message::user("Final question"));

        let budget = BudgetConfig {
            max_result_size_chars: 100_000,
            max_aggregate_chars: 200,
        };
        cm.truncate_to_budget(&budget);

        // System prompt should still be first
        assert_eq!(cm.get_messages()[0].role, MessageRole::System);
        // Last message should be the user question
        assert_eq!(cm.get_messages().last().unwrap().role, MessageRole::User);
    }

    #[test]
    fn truncation_keeps_essential_messages_even_when_the_budget_is_too_small() {
        let messages = [
            Message::system("System prompt"),
            Message::assistant("Earlier answer"),
            Message::user("What is next?"),
            Message::assistant("Check the outline."),
        ];
        let mut context = ContextManager::new(1000);
        for message in &messages {
            context.add_message(message.clone());
        }
        let mut budget = BudgetConfig {
            max_result_size_chars: 1000,
            max_aggregate_chars: 1000,
        };
        context.truncate_to_budget(&budget);
        assert_eq!(context.get_messages(), &messages);

        budget.max_aggregate_chars = 1;
        context.truncate_to_budget(&budget);
        assert_eq!(
            context.get_messages(),
            &[messages[0].clone(), messages[2].clone(), messages[3].clone()]
        );
    }

    // ---- ContextCompressor tests ----

    #[test]
    fn test_compressor_no_op_when_small() {
        let compressor = ContextCompressor::new(4);
        assert!(compressor.compress(&[]).is_empty());
        let msgs = vec![
            Message::system("You are helpful"),
            Message::user("Hi"),
            Message::assistant("Hello!"),
        ];
        let result = compressor.compress(&msgs);
        // Only 3 messages total, recent_count=4 covers all, middle is empty => no-op.
        assert_eq!(result.len(), msgs.len());
    }

    #[test]
    fn compaction_counts_blank_older_messages_and_keeps_the_newest_turn() {
        let compressor = ContextCompressor::new(1);
        let latest = Message::user("What is next?");
        let compressed = compressor.compress(&[
            Message::assistant(" "),
            Message::assistant(""),
            latest.clone(),
        ]);
        let [summary, turn] = compressed.as_slice() else {
            panic!("expected a summary and the newest turn, got {compressed:?}");
        };
        assert_eq!(summary.role, MessageRole::System);
        assert!(summary
            .content
            .as_deref()
            .unwrap()
            .contains("2 message(s) were compressed."));
        assert_eq!(turn, &latest);
    }

    #[test]
    fn test_compressor_replaces_middle_with_summary() {
        let compressor = ContextCompressor::new(2);
        let msgs = vec![
            Message::system("System prompt"),
            Message::user("Question 1"),
            Message::assistant("Answer 1"),
            Message::user("Question 2"),
            Message::assistant("Answer 2"),
            Message::user("Question 3"),
            Message::assistant("Answer 3"),
        ];

        let result = compressor.compress(&msgs);

        // Expected layout: [system prompt] [summary] [last 2 messages]
        assert!(result.len() <= msgs.len());
        // First message is still the system prompt.
        assert_eq!(result[0].role, MessageRole::System);
        assert_eq!(result[0].content.as_deref(), Some("System prompt"));
        // Second message is the summary (also System role).
        assert_eq!(result[1].role, MessageRole::System);
        assert!(result[1]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("[Conversation summary]"));
        // Last 2 messages preserved.
        assert_eq!(result[result.len() - 2].role, MessageRole::User);
        assert_eq!(result[result.len() - 1].role, MessageRole::Assistant);
    }

    fn terminal_call(n: usize) -> ToolCall {
        ToolCall {
            id: format!("call_{n}"),
            function: FunctionCall {
                name: "terminal".into(),
                arguments: format!("{{\"command\":\"cat part{n}.txt\"}}"),
            },
            extra_content: None,
        }
    }

    #[test]
    fn a_prune_record_keeps_only_the_calls_whose_results_it_replaced() {
        let mut step = Message::assistant("");
        step.tool_calls = Some(vec![terminal_call(1), terminal_call(2)]);
        let before = vec![
            Message::user("read both"),
            step,
            Message::tool_result("call_1", "one"),
            Message::tool_result("call_2", "two"),
        ];
        let mut after = before.clone();
        after[2].content = Some("stub".into());

        let kept = replaced_with_calls(&before, &after);

        assert_eq!(kept.len(), 2, "{kept:?}");
        let calls = kept[0].tool_calls.as_ref().expect("the call");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(kept[1].content.as_deref(), Some("one"));
    }

    /// Compress `history` with the default budget; returns how many
    /// compressions ran and the kept messages.
    fn compress_default(history: Vec<Message>) -> (usize, Vec<Message>) {
        let mut cm = ContextManager::default_budget();
        for message in history {
            cm.add_message(message);
        }
        cm.compress();
        (cm.take_compressed_transcripts().len(), cm.get_messages().to_vec())
    }

    /// A history whose last assistant turn calls a tool 6 times with results
    /// past the compression point, so the last 4 messages start inside that
    /// turn; `note` goes between the call and its results.
    fn six_call_turn(note: Option<&str>) -> Vec<Message> {
        let mut history = vec![
            Message::system("System prompt"),
            Message::user("List the files."),
            Message::assistant("part1.txt to part6.txt."),
            Message::user("Read the 6 files."),
            Message::assistant_with_tool_calls(None, (1..=6).map(terminal_call).collect()),
        ];
        history.extend(note.map(Message::system));
        history.extend(
            (1..=6).map(|n| Message::tool_result(format!("call_{n}"), "x".repeat(40_000))),
        );
        history
    }

    /// The first kept message after the system block is the user's `prompt`,
    /// each kept tool result follows a kept call with its id, and each kept
    /// call has a later result; returns the number of results.
    fn assert_valid_kept(kept: &[Message], prompt: &str) -> usize {
        let first = kept
            .iter()
            .find(|m| m.role != MessageRole::System)
            .expect("a kept turn");
        assert_eq!(
            (first.role, first.content.as_deref()),
            (MessageRole::User, Some(prompt))
        );
        let mut called: HashSet<&str> = HashSet::new();
        let mut answered: HashSet<&str> = HashSet::new();
        for m in kept {
            called.extend(m.tool_calls.iter().flatten().map(|tc| tc.id.as_str()));
            if m.role == MessageRole::Tool {
                let id = m.tool_call_id.as_deref().unwrap_or_default();
                assert!(called.contains(id), "result {id} kept without its call");
                answered.insert(id);
            }
        }
        assert_eq!(called, answered, "every kept call needs its result");
        answered.len()
    }

    #[test]
    fn test_compress_keeps_tool_results_with_their_call() {
        let (compressions, kept) = compress_default(six_call_turn(None));
        assert_eq!(compressions, 1);
        assert_eq!(assert_valid_kept(&kept, "Read the 6 files."), 6);
    }

    #[test]
    fn test_compress_keeps_tool_results_with_their_call_past_a_note() {
        let (compressions, kept) = compress_default(six_call_turn(Some("Policy note")));
        assert_eq!(compressions, 1);
        assert_eq!(assert_valid_kept(&kept, "Read the 6 files."), 6);
    }

    #[test]
    fn test_compress_leaves_a_lone_user_turn_uncompressed() {
        // Without the earlier exchange, keeping the 6-call turn and its user
        // message leaves nothing to summarise.
        let mut history = six_call_turn(None);
        history.drain(1..3);
        let (compressions, kept) = compress_default(history.clone());
        assert_eq!(compressions, 0);
        assert_eq!(kept, history);
    }

    #[test]
    fn test_compress_leaves_a_kept_result_without_its_call_uncompressed() {
        // The last 4 messages hold a result whose call is not in the history.
        let history = vec![
            Message::system("System prompt"),
            Message::user("First."),
            Message::assistant("One."),
            Message::user("Second."),
            Message::assistant("Two."),
            Message::user("Third."),
            Message::tool_result("call_gone", "x".repeat(200_000)),
            Message::assistant("Three."),
        ];
        let (compressions, kept) = compress_default(history.clone());
        assert_eq!(compressions, 0);
        assert_eq!(kept, history);
    }

    #[test]
    fn test_compress_keeps_the_user_turn_before_kept_calls() {
        // One call per turn: the last 4 messages are 2 whole tool turns and
        // the only user message is older.
        let mut history = vec![
            Message::system("System prompt"),
            Message::user("Read the 4 files."),
        ];
        for n in 1..=4 {
            history.push(Message::assistant_with_tool_calls(
                None,
                vec![terminal_call(n)],
            ));
            history.push(Message::tool_result(
                format!("call_{n}"),
                "x".repeat(45_000),
            ));
        }
        let (compressions, kept) = compress_default(history);
        assert_eq!(compressions, 1);
        assert_eq!(assert_valid_kept(&kept, "Read the 4 files."), 2);
    }

    #[test]
    fn test_context_manager_compress_under_threshold() {
        // With 10k budget, 80% = 8k. Short messages won't trigger compression.
        let mut cm = ContextManager::new(10_000);
        cm.add_message(Message::system("System prompt"));
        cm.add_message(Message::user("Hi"));
        cm.add_message(Message::assistant("Hello!"));

        let len_before = cm.len();
        cm.compress();
        assert_eq!(cm.len(), len_before);
    }

    #[test]
    fn reset_drops_the_protected_head() {
        let mut cm = ContextManager::with_compressor(300, ContextCompressor::new(2));
        cm.add_message(Message::user("prefill"));
        cm.protect_prefill(0..1);
        cm.reset();
        for i in 0..10 {
            cm.add_message(Message::user(format!("question {i}, long enough to fill the budget")));
            cm.add_message(Message::assistant(format!("answer {i}, long enough to fill the budget")));
        }
        cm.compress();
        assert_eq!(cm.take_compressed_transcripts().len(), 1);
        // The first question is summarised, not kept as a protected head.
        assert_eq!(cm.get_messages()[0].role, MessageRole::System);
    }

    #[test]
    fn taken_transcripts_leave_out_the_prefill() {
        let mut cm = ContextManager::with_compressor(300, ContextCompressor::new(2));
        let prefill = [
            Message::user("prefill question"),
            Message::assistant("prefill answer"),
        ];
        let turns: Vec<Message> = (0..10)
            .flat_map(|i| {
                [
                    Message::user(format!("question {i}, long enough to fill the budget")),
                    Message::assistant(format!("answer {i}, long enough to fill the budget")),
                ]
            })
            .collect();
        cm.add_message(Message::system("System prompt"));
        prefill.iter().cloned().for_each(|m| cm.add_message(m));
        cm.protect_prefill(1..3);
        turns.iter().cloned().for_each(|m| cm.add_message(m));
        cm.compress();

        let mut replaced = vec![Message::system("System prompt")];
        replaced.extend(turns);
        assert_eq!(cm.take_compressed_transcripts(), vec![replaced]);
        assert_eq!(cm.get_messages()[1..3], prefill, "the model still sees the prefill");
    }

    #[test]
    fn pruned_transcript_keeps_one_assistant_message_for_multiple_results() {
        let dir = tempfile::tempdir().unwrap();
        let mut cm = ContextManager::new(100_000);
        cm.set_tool_result_archive(dir.path().join(tool_result_prune::PRUNED_SUBDIR));
        let calls: Vec<_> = ["north", "south", "west"]
            .into_iter()
            .map(|site| ToolCall {
                id: site.to_string(),
                function: FunctionCall {
                    name: "observations".into(),
                    arguments: serde_json::json!({"site": site}).to_string(),
                },
                extra_content: None,
            })
            .collect();
        let north = Message::tool_result("north", "N".repeat(tool_result_prune::MIN_RESULT_CHARS));
        let south = Message::tool_result("south", "S".repeat(tool_result_prune::MIN_RESULT_CHARS));
        let west = Message::tool_result("west", "Dry");
        for message in [
            Message::user("Collect three weather readings"),
            Message::assistant_with_tool_calls(None, calls.clone()),
            north.clone(),
            south.clone(),
            west.clone(),
        ] {
            cm.add_message(message);
        }
        for index in 0..tool_result_prune::PROTECT_LAST_N / 2 {
            cm.add_message(Message::user(format!("Recent question {index}")));
            cm.add_message(Message::assistant(format!("Recent answer {index}")));
        }

        let outcome = cm.prune_tool_results("weather-readings", 1);
        assert_eq!(outcome.pruned, 2);
        assert_eq!(cm.get_messages()[4], west);
        let expected = vec![
            Message::assistant_with_tool_calls(None, calls[..2].to_vec()),
            north,
            south,
        ];
        assert_eq!(cm.pruned_originals(), &[expected]);
    }

    #[test]
    fn test_context_manager_compress_over_threshold() {
        // Budget large enough for the summary + recent messages, but small
        // enough that the 80% threshold (240 chars) is exceeded by the
        // full conversation.
        let mut cm = ContextManager::with_compressor(
            300, // 300 chars budget => 80% threshold = 240 chars
            ContextCompressor::new(2),
        );
        cm.add_message(Message::system("System prompt"));
        // Add enough messages to exceed 240 chars.
        for i in 0..10 {
            cm.add_message(Message::user(format!(
                "This is question number {i} with enough text to be long"
            )));
            cm.add_message(Message::assistant(format!(
                "This is answer number {i} also fairly long to fill up the budget"
            )));
        }
        cm.add_message(Message::user("Short q"));
        cm.add_message(Message::assistant("Short a"));

        let len_before = cm.len();
        assert!(
            cm.total_chars() > 240,
            "should be over threshold before compress"
        );
        cm.compress();
        // After compression the message count should be smaller.
        assert!(
            cm.len() < len_before,
            "compression should reduce message count"
        );
        // System prompt preserved.
        assert_eq!(
            cm.get_messages()[0].content.as_deref(),
            Some("System prompt")
        );
        // A summary message should appear after the system prompt.
        assert!(cm.get_messages().len() >= 2);
        assert_eq!(cm.get_messages()[1].role, MessageRole::System);
        assert!(cm.get_messages()[1]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("[Conversation summary]"));
    }

    #[test]
    fn repeated_compression_retains_instructions_and_one_bounded_summary() {
        let original = Message::system("[Conversation summary] Keep this instruction.");
        let mut messages = vec![original.clone(), Message::user("Ship the design")];
        let compressor = ContextCompressor::new(4);
        for turn in 0..600 {
            let latest = Message::user(format!("Turn {turn}"));
            messages.extend([latest.clone(), Message::assistant("x".repeat(4000))]);
            messages = compressor.compress(&messages);
            assert_eq!(messages[0], original);
            assert!(messages.len() <= 7);
            assert!(messages.contains(&latest));
            if turn > 3 {
                assert_eq!(messages[1].name.as_deref(), Some(SUMMARY_NAME));
                let summary = messages[1].content.as_deref().unwrap();
                assert!(summary.contains("Ship the design"));
                assert!(summary.chars().count() <= 2051);
                assert_eq!(messages.iter().filter(|m| m.role == MessageRole::System).count(), 2);
            }
        }
    }

    #[test]
    fn repeated_compression_keeps_previous_decisions_and_unicode_topic_excerpts() {
        let compressor = ContextCompressor::new(2);
        let messages = vec![
            Message::user(format!("{} Blue Sky in June", "İ".repeat(200))),
            Message::assistant("Use the earlier date."),
            Message::tool_result("lookup", "Thursday"),
            Message::user("Next step"),
            Message::assistant("Ready"),
        ];
        let mut first = compressor.compress_with_focus(&messages, "blue sky");
        first.extend([Message::user("Continue"), Message::assistant("Done")]);
        let refocused = compressor.compress_with_focus(&first, "unrelated topic");
        let summary = refocused[0].content.as_deref().unwrap();
        assert!(!summary.contains("Requested topic:"), "{summary}");
        let second = compressor.compress(&first);
        let saved = second[0].content.as_deref().unwrap();
        for expected in ["Blue Sky in June", "Use the earlier date.", "Thursday"] {
            assert!(saved.contains(expected), "{saved}");
        }
    }

    #[test]
    fn test_build_summary_truncates() {
        let passage = "河".repeat(190);
        let msgs: Vec<Message> = (0..5)
            .flat_map(|i| {
                [
                    Message::user(format!("Question {i} {passage}")),
                    Message::assistant(format!("Answer {i} {passage}")),
                    Message::tool_result(format!("call-{i}"), format!("Result {i} {passage}")),
                ]
            })
            .collect();
        let summary = ContextCompressor::build_summary(&msgs, &[], "");
        assert!(summary.contains("[Conversation summary]"));
        assert!(summary.contains("Tool outputs and execution state:"));
        assert_eq!(summary.chars().count(), 2048 + 3);
        assert!(summary.ends_with("..."));
    }

    // ---- SOUL.md and SystemPromptBuilder tests ----

    #[test]
    fn test_load_soul_md_from_nonexistent() {
        let result = load_soul_md_from(Path::new("/tmp/nonexistent/SOUL.md"));
        assert!(result.is_none());
    }

    #[test]
    fn test_load_soul_md_from_file() {
        let tmp = tempfile::tempdir().unwrap();
        let soul_path = tmp.path().join("SOUL.md");
        std::fs::write(&soul_path, "You are a pirate assistant.").unwrap();

        let result = load_soul_md_from(&soul_path);
        assert_eq!(result.as_deref(), Some("You are a pirate assistant."));
    }

    #[test]
    fn test_load_soul_md_empty_file() {
        let tmp = tempfile::tempdir().unwrap();
        let soul_path = tmp.path().join("SOUL.md");
        std::fs::write(&soul_path, "   ").unwrap();

        let result = load_soul_md_from(&soul_path);
        assert!(result.is_none());
    }

    #[test]
    fn test_load_soul_md_ignores_legacy_template() {
        let tmp = tempfile::tempdir().unwrap();
        let soul_path = tmp.path().join("SOUL.md");
        std::fs::write(
            &soul_path,
            format!("\u{feff}{LEGACY_INSTALLER_SOUL_TEMPLATE}\r\n"),
        )
        .unwrap();

        assert!(is_legacy_template_soul(
            &std::fs::read_to_string(&soul_path).unwrap()
        ));
        assert!(load_soul_md_from(&soul_path).is_none());
    }

    #[test]
    fn test_legacy_template_detection_preserves_custom_persona() {
        let custom = format!("{LEGACY_INSTALLER_SOUL_TEMPLATE}\nYou are a helpful pirate.");

        assert!(!is_legacy_template_soul(&custom));
    }

    #[test]
    fn test_load_soul_md_from_home_uses_explicit_home() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("SOUL.md"), "Use explicit home.").unwrap();

        let result = load_soul_md_from_home(Some(tmp.path().to_string_lossy().as_ref()));

        assert_eq!(result.as_deref(), Some("Use explicit home."));
    }

    #[test]
    fn test_ensure_default_soul_md_creates_default() {
        let tmp = tempfile::tempdir().unwrap();

        let outcome = ensure_default_soul_md(tmp.path()).unwrap();

        assert_eq!(outcome, SoulSeedOutcome::Created);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("SOUL.md")).unwrap(),
            DEFAULT_AGENT_IDENTITY
        );
    }

    #[test]
    fn test_ensure_default_soul_md_upgrades_legacy_template() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("SOUL.md"),
            format!("{LEGACY_UPSTREAM_SOUL_TEMPLATE_WITH_EXAMPLES}\n"),
        )
        .unwrap();

        let outcome = ensure_default_soul_md(tmp.path()).unwrap();

        assert_eq!(outcome, SoulSeedOutcome::UpgradedLegacy);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("SOUL.md")).unwrap(),
            DEFAULT_AGENT_IDENTITY
        );
    }

    #[test]
    fn test_ensure_default_soul_md_preserves_custom_persona() {
        let tmp = tempfile::tempdir().unwrap();
        let soul_path = tmp.path().join("SOUL.md");
        std::fs::write(&soul_path, "Custom persona.").unwrap();

        let outcome = ensure_default_soul_md(tmp.path()).unwrap();

        assert_eq!(outcome, SoulSeedOutcome::Preserved);
        assert_eq!(
            std::fs::read_to_string(soul_path).unwrap(),
            "Custom persona."
        );
    }

    /// A personality resolved against an empty home, so a user's
    /// `personalities/<name>.md` in the real home cannot replace a built-in.
    fn builtin_persona(name: &str) -> Option<String> {
        let home = tempfile::tempdir().unwrap();
        resolve_personality(name, Some(home.path().to_string_lossy().as_ref()))
    }

    #[test]
    fn test_resolve_personality_builtin() {
        let coder = builtin_persona("coder").unwrap_or_default();
        assert!(coder.contains("`coder` persona"));
    }

    #[test]
    fn test_resolve_personality_prefers_user_file() {
        let tmp = tempfile::tempdir().unwrap();
        let personalities_dir = tmp.path().join("personalities");
        std::fs::create_dir_all(&personalities_dir).unwrap();
        std::fs::write(
            personalities_dir.join("coder.md"),
            "Custom coder persona from user profile.",
        )
        .unwrap();

        let resolved = resolve_personality("coder", Some(tmp.path().to_string_lossy().as_ref()))
            .unwrap_or_default();
        assert_eq!(resolved, "Custom coder persona from user profile.");
    }

    #[test]
    fn test_load_context_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx_dir = tmp.path().join("context");
        std::fs::create_dir_all(&ctx_dir).unwrap();
        std::fs::write(ctx_dir.join("01-rules.md"), "Rule 1: Be helpful").unwrap();
        std::fs::write(ctx_dir.join("02-style.txt"), "Use formal tone").unwrap();
        std::fs::write(ctx_dir.join("ignored.json"), "{}").unwrap();

        let content = load_context_files(tmp.path());
        assert!(content.contains("Rule 1: Be helpful"));
        assert!(content.contains("Use formal tone"));
        assert!(!content.contains("{}"));
    }

    #[test]
    fn test_load_context_files_empty_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let content = load_context_files(tmp.path());
        assert!(content.is_empty());
    }

    #[test]
    fn test_system_prompt_builder() {
        let mut builder = SystemPromptBuilder::new()
            .with_personality(Some("You are Hermes."))
            .with_system_message("Be concise.")
            .with_memory_context("<memory-context>User likes Rust</memory-context>")
            .with_timestamp(Some("gpt-4o"), None);

        let prompt = builder.build();
        assert!(prompt.contains("You are Hermes."));
        assert!(prompt.contains("Be concise."));
        assert!(prompt.contains("User likes Rust"));
        assert!(prompt.contains("gpt-4o"));
    }

    #[test]
    fn test_system_prompt_builder_default_identity() {
        let mut builder = SystemPromptBuilder::new().with_personality(None);

        let prompt = builder.build();
        assert!(prompt.contains("Hermes"));
    }

    #[test]
    fn test_system_prompt_builder_caching() {
        let mut builder = SystemPromptBuilder::new().with_personality(Some("Test"));

        // First build
        let p1 = builder.build().to_string();
        // Second build should return cached
        let p2 = builder.build().to_string();
        assert_eq!(p1, p2);

        // Invalidate
        builder.invalidate();
        assert!(builder.cached().is_none());

        // Rebuild
        let p3 = builder.build().to_string();
        assert_eq!(p1, p3);
    }

    #[test]
    fn test_system_prompt_builder_skips_empty() {
        let mut builder = SystemPromptBuilder::new()
            .with_personality(Some("Identity"))
            .with_system_message("")
            .with_memory_context("   ")
            .with_tool_guidance("")
            .with_skills_prompt("");

        let prompt = builder.build();
        assert_eq!(prompt, "Identity");
    }

    #[test]
    fn test_load_builtin_memory_snapshot_reads_memories_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let memories = tmp.path().join("memories");
        std::fs::create_dir_all(&memories).unwrap();
        std::fs::write(
            memories.join("MEMORY.md"),
            "Use ripgrep for search\n§\nUse ripgrep for search\n§\nWorkspace is Rust",
        )
        .unwrap();
        std::fs::write(
            memories.join("USER.md"),
            "Name: Alice\n§\nPrefers concise Chinese",
        )
        .unwrap();

        let (memory_block, user_block) =
            load_builtin_memory_snapshot(Some(tmp.path().to_string_lossy().as_ref()));

        let memory_block = memory_block.unwrap_or_default();
        let user_block = user_block.unwrap_or_default();
        assert!(memory_block.contains("MEMORY (your personal notes)"));
        assert!(memory_block.contains("Use ripgrep for search"));
        assert!(memory_block.contains("Workspace is Rust"));
        assert_eq!(memory_block.matches("Use ripgrep for search").count(), 1);
        assert!(user_block.contains("USER PROFILE (who the user is)"));
        assert!(user_block.contains("Name: Alice"));
    }

    #[test]
    fn test_load_project_memory_snapshot_is_workspace_isolated() {
        let ws_a = tempfile::tempdir().unwrap();
        let ws_b = tempfile::tempdir().unwrap();
        assert!(load_project_memory_snapshot(None).is_none());
        assert!(load_project_memory_snapshot(Some(ws_b.path())).is_none());

        let pm = ws_a.path().join(".hermes").join("project-memory");
        std::fs::create_dir_all(&pm).unwrap();
        std::fs::write(pm.join("MEMORY.md"), "Workspace A invariant").unwrap();

        let snap_a = load_project_memory_snapshot(Some(ws_a.path())).unwrap();
        assert!(snap_a.contains("Workspace A invariant"));
        assert!(load_project_memory_snapshot(Some(ws_b.path())).is_none());

        // Regular file as workspace root returns None.
        let file_root = ws_b.path().join("not_a_dir");
        std::fs::write(&file_root, "x").unwrap();
        assert!(load_project_memory_snapshot(Some(&file_root)).is_none());

        // Directory in place of MEMORY.md returns None.
        let ws_dir_mem = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(
            ws_dir_mem
                .path()
                .join(".hermes")
                .join("project-memory")
                .join("MEMORY.md"),
        )
        .unwrap();
        assert!(load_project_memory_snapshot(Some(ws_dir_mem.path())).is_none());

        // Symlinked MEMORY.md returns None.
        #[cfg(unix)]
        {
            let ws_link = tempfile::tempdir().unwrap();
            let pm_link = ws_link.path().join(".hermes").join("project-memory");
            std::fs::create_dir_all(&pm_link).unwrap();
            std::os::unix::fs::symlink(pm.join("MEMORY.md"), pm_link.join("MEMORY.md")).unwrap();
            assert!(load_project_memory_snapshot(Some(ws_link.path())).is_none());
        }
    }

    #[test]
    fn test_persona_snapshot_coder() {
        let p = builtin_persona("coder").unwrap();
        assert!(p.contains("`coder` persona"));
        assert!(p.contains("correctness"));
    }

    #[test]
    fn test_persona_snapshot_writer() {
        let p = builtin_persona("writer").unwrap();
        assert!(p.contains("`writer` persona"));
        assert!(p.contains("clarity"));
    }

    #[test]
    fn test_persona_snapshot_analyst() {
        let p = builtin_persona("analyst").unwrap();
        assert!(p.contains("`analyst` persona"));
        assert!(p.contains("evidence"));
    }

    #[test]
    fn test_persona_snapshot_concise() {
        let p = builtin_persona("concise").unwrap();
        assert!(p.contains("`concise` persona"));
        assert!(p.contains("brevity"));
    }

    #[test]
    fn test_persona_snapshot_creative() {
        let p = builtin_persona("creative").unwrap();
        assert!(p.contains("`creative` persona"));
        assert!(p.contains("idea generation"));
    }

    #[test]
    fn test_persona_snapshot_technical() {
        let p = builtin_persona("technical").unwrap();
        assert!(p.contains("`technical` persona"));
        assert!(p.contains("systems-level"));
    }

    #[test]
    fn test_persona_snapshot_companion() {
        let p = builtin_persona("companion").unwrap();
        assert!(p.contains("`companion` persona"));
        assert!(p.contains("active listening"));
    }

    #[test]
    fn test_persona_snapshot_decision_coach() {
        let p = builtin_persona("decision-coach").unwrap();
        assert!(p.contains("`decision-coach` persona"));
        assert!(p.contains("trade-offs"));
    }

    #[test]
    fn test_persona_snapshot_reflective() {
        let p = builtin_persona("reflective").unwrap();
        assert!(p.contains("`reflective` persona"));
        assert!(p.contains("follow-up questions"));
    }

    #[test]
    fn test_persona_snapshot_security_auditor() {
        let p = builtin_persona("security-auditor").unwrap();
        assert!(p.contains("`security-auditor` persona"));
        assert!(p.contains("threat modeling"));
    }

    #[test]
    fn test_persona_snapshot_release_manager() {
        let p = builtin_persona("release-manager").unwrap();
        assert!(p.contains("`release-manager` persona"));
        assert!(p.contains("rollback"));
    }

    #[test]
    fn test_persona_snapshot_ops_sre() {
        let p = builtin_persona("ops-sre").unwrap();
        assert!(p.contains("`ops-sre` persona"));
        assert!(p.contains("observability"));
    }

    #[test]
    fn test_persona_snapshot_mcp_integrator() {
        let p = builtin_persona("mcp-integrator").unwrap();
        assert!(p.contains("`mcp-integrator` persona"));
        assert!(p.contains("protocol contracts"));
    }

    #[test]
    fn test_persona_snapshot_quant_researcher() {
        let p = builtin_persona("quant-researcher").unwrap();
        assert!(p.contains("`quant-researcher` persona"));
        assert!(p.contains("risk-adjusted"));
    }

    #[test]
    fn test_persona_snapshot_performance_engineer() {
        let p = builtin_persona("performance-engineer").unwrap();
        assert!(p.contains("`performance-engineer` persona"));
        assert!(p.contains("profiling-first"));
    }

    #[test]
    fn test_persona_snapshot_research_scout() {
        let p = builtin_persona("research-scout").unwrap();
        assert!(p.contains("`research-scout` persona"));
        assert!(p.contains("source quality"));
    }

    #[test]
    fn test_builtin_personality_names_contains_new_modes() {
        let names = builtin_personality_names();
        assert!(names.contains(&"companion"));
        assert!(names.contains(&"decision-coach"));
        assert!(names.contains(&"reflective"));
        assert!(names.contains(&"security-auditor"));
        assert!(names.contains(&"release-manager"));
        assert!(names.contains(&"ops-sre"));
        assert!(names.contains(&"mcp-integrator"));
        assert!(names.contains(&"quant-researcher"));
        assert!(names.contains(&"performance-engineer"));
        assert!(names.contains(&"research-scout"));
    }

    #[test]
    fn test_builtin_personality_descriptions_cover_all_names() {
        let names = builtin_personality_names();
        let descriptions = builtin_personality_descriptions();
        assert_eq!(descriptions.len(), names.len());
        for (name, desc) in descriptions {
            assert!(names.contains(name));
            assert!(!desc.trim().is_empty());
        }
    }

    #[test]
    fn test_persona_unknown_returns_none() {
        assert!(builtin_persona("pirate").is_none());
    }

    #[test]
    fn test_persona_default_is_neutral() {
        assert!(builtin_persona("default").is_none());
    }

    #[test]
    fn test_persona_system_prompt_deltas() {
        let base = {
            let mut b = SystemPromptBuilder::new().with_personality(None);
            b.build().to_string()
        };

        let coder_prompt = {
            let p = builtin_persona("coder").unwrap();
            let mut b = SystemPromptBuilder::new().with_personality(Some(&p));
            b.build().to_string()
        };

        assert!(!base.contains("`coder` persona"));
        assert!(coder_prompt.contains("`coder` persona"));
        assert!(coder_prompt.contains("correctness"));
    }
}
