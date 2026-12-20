mod coverage_agent_loop_part4 {
    use super::coverage_agent_loop::{
        base_cfg, make_schema, make_tc, resp, with_trace, PrefetchMemoryPlugin, QueueProvider,
    };
    use super::*;
    use hermes_core::{FunctionCallDelta, StreamDelta, ToolCallDelta};

    #[test]
    fn prompt_llm_and_stream_collect_edge_branches() {
        let _lock = env_test_lock();
        let home = tempfile::tempdir().unwrap();
        let mut cfg = base_cfg(home.path());
        cfg.personality = Some("unknown_single_word".into());
        cfg.extra_body = Some(json!([1, 2]));
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), Arc::new(DummyProvider));
        let _ = agent.build_system_prompt("", &[], "gpt-4o");
        assert_eq!(
            agent.extra_body_for_api_mode(&ApiMode::ChatCompletions),
            Some(json!([1, 2]))
        );

        // coerce_textual_tool_calls with empty plain text
        let msg = Message::assistant("<tool_call>{\"name\":\"echo\",\"arguments\":{}}</tool_call>");
        let (coerced, calls, parsed) = AgentLoop::coerce_textual_tool_calls(msg);
        assert!(parsed && calls.len() == 1 && coerced.content.is_none());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ctx = ContextManager::new(4000);
        let tools = vec![make_schema("echo")];

        with_trace(|| {
            // Tool-payload validation error on nous:openai/gpt-4o with and without route + no API key
            let _k1 = EnvVarGuard::remove("NOUS_API_KEY");
            let _k2 = EnvVarGuard::remove("HERMES_NOUS_API_KEY");
            let mut n_cfg = base_cfg(home.path());
            n_cfg.model = "nous:openai/gpt-4o".into();
            n_cfg.provider = Some("nous".into());
            n_cfg.retry.max_retries = 0;
            let provider = QueueProvider::from_responses(vec![
                Err(AgentError::LlmApi(
                    "invalid_request_error: tools schema invalid".into(),
                )),
                Ok(resp(Some("recovered"), None, Some("stop"))),
            ]);
            let n_agent = AgentLoop::new(n_cfg.clone(), Arc::new(ToolRegistry::new()), provider);
            let r = rt
                .block_on(n_agent.call_llm_with_retry(&ctx, &tools, None, None))
                .unwrap();
            assert_eq!(r.message.content.as_deref(), Some("recovered"));

            // With route metadata + rate-limit retry exhaustion (model == BUILTIN_DEGRADE_MODEL so failover chain is empty)
            let mut rl_cfg = base_cfg(home.path());
            rl_cfg.model = "openai:gpt-4o-mini".into();
            rl_cfg.retry.max_retries = 1;
            rl_cfg.retry.base_delay_ms = 1;
            rl_cfg.retry.max_delay_ms = 2;
            rl_cfg.retry.fallback_model = None;
            rl_cfg.retry.fallback_models.clear();
            let rl_provider = QueueProvider::from_responses(vec![
                Err(AgentError::LlmApi("429 rate limit exceeded".into())),
                Err(AgentError::LlmApi("429 rate limit exceeded".into())),
            ]);
            let rl_agent = AgentLoop::new(rl_cfg, Arc::new(ToolRegistry::new()), rl_provider);
            let mut route = rl_agent.turn_route_cost_guard("nonexistent_cov:m".into());
            route.provider = Some("nonexistent_cov".into());
            route.route_label = Some("cov-route".into());
            route.command = Some("cov-cmd".into());
            assert!(rt
                .block_on(rl_agent.call_llm_with_retry(&ctx, &tools, Some(&route), None))
                .is_err());

            // stream_max_lifetime overflow -> Config error
            let mut life_cfg = base_cfg(home.path());
            // Windows Instant accepts a wider range than Unix timespec.
            let oversized = if cfg!(windows) { f64::MAX } else { 1.5e19 };
            life_cfg.stream_max_lifetime = Some(oversized);
            let life_agent = AgentLoop::new(
                life_cfg,
                Arc::new(ToolRegistry::new()),
                Arc::new(DummyProvider),
            );
            assert!(matches!(
                rt.block_on(life_agent.collect_stream_llm_response(
                    &ctx,
                    &[],
                    None,
                    "gpt-4o",
                    None,
                    &|_| {}
                )),
                Err(AgentError::Config(_))
            ));

            // 401 stream error without OAuth store -> unauthorized_retry.record returns false
            let unauth = QueueProvider::from_streams(vec![vec![Err(AgentError::AuthFailed(
                "401 unauthorized".into(),
            ))]]);
            let u_agent =
                AgentLoop::new(base_cfg(home.path()), Arc::new(ToolRegistry::new()), unauth);
            assert!(rt
                .block_on(u_agent.collect_stream_llm_response(
                    &ctx,
                    &[],
                    None,
                    "gpt-4o",
                    None,
                    &|_| {}
                ))
                .is_err());

            // "API error 401 " matches is_unauthorized_error -> enters OAuth refresh, declines retry
            let unauth_api = QueueProvider::from_streams(vec![vec![Err(AgentError::LlmApi(
                "API error 401 Unauthorized".into(),
            ))]]);
            let ua_agent =
                AgentLoop::new(base_cfg(home.path()), Arc::new(ToolRegistry::new()), unauth_api);
            assert!(rt
                .block_on(ua_agent.collect_stream_llm_response(
                    &ctx,
                    &[],
                    None,
                    "gpt-4o",
                    None,
                    &|_| {}
                ))
                .is_err());

            // Stream partial tool call retry + thinking callback + scrubbed-empty chunk + args-only delta
            let thinking_seen = Arc::new(Mutex::new(String::new()));
            let thinking_ref = thinking_seen.clone();
            let stream_provider = QueueProvider::from_streams(vec![
                // Attempt 1: transient error before deltas
                vec![Err(AgentError::Timeout("timeout".into()))],
                // Attempt 2: content + partial tool call (no id, only args) + transient error
                vec![
                    Ok(StreamChunk {
                        delta: Some(StreamDelta {
                            content: Some("hi".into()),
                            tool_calls: Some(vec![ToolCallDelta {
                                index: 0,
                                id: None,
                                function: Some(FunctionCallDelta {
                                    name: None,
                                    arguments: Some("{".into()),
                                }),
                            }]),
                            extra: Some(json!({"thinking": "thought"})),
                        }),
                        finish_reason: None,
                        usage: None,
                    }),
                    Err(AgentError::Timeout("connection reset".into())),
                ],
                // Attempt 3: scrubbed-empty chunk + final text
                vec![
                    Ok(StreamChunk {
                        delta: Some(StreamDelta {
                            content: Some("<memory-context>hidden</memory-context>".into()),
                            tool_calls: None,
                            extra: None,
                        }),
                        finish_reason: None,
                        usage: None,
                    }),
                    Ok(StreamChunk {
                        delta: Some(StreamDelta {
                            content: Some("ok".into()),
                            tool_calls: None,
                            extra: None,
                        }),
                        finish_reason: Some("stop".into()),
                        usage: None,
                    }),
                ],
            ]);
            let mut s_cfg = base_cfg(home.path());
            s_cfg.stream_read_max_retries = 3;
            let s_agent = AgentLoop::new(s_cfg, Arc::new(ToolRegistry::new()), stream_provider)
                .with_callbacks(AgentCallbacks {
                    on_thinking: Some(Box::new(move |t| {
                        thinking_ref.lock().unwrap().push_str(t);
                    })),
                    ..Default::default()
                });
            let out = rt
                .block_on(s_agent.collect_stream_llm_response(
                    &ctx,
                    &[],
                    None,
                    "gpt-4o",
                    None,
                    &|_| {},
                ))
                .unwrap();
            assert!(matches!(out, StreamCollectOutcome::Complete(_)));
            assert_eq!(*thinking_seen.lock().unwrap(), "thought");
        });
    }

    #[test]
    fn run_and_run_stream_shared_edge_branches() {
        let _lock = env_test_lock();
        let home = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        with_trace(|| {
            // 1) ContextLattice hints + memory nudge + memory prefetch + tool call + evolution counter + lsp note
            let mut reg = ToolRegistry::new();
            reg.register(
                "memory",
                make_schema("memory"),
                Arc::new(|_| Ok("ok".into())),
            );
            reg.register(
                "contextlattice_search",
                make_schema("contextlattice_search"),
                Arc::new(|_| Ok("ok".into())),
            );
            let reg = Arc::new(reg);
            let mut mm = MemoryManager::new();
            mm.add_provider(Arc::new(PrefetchMemoryPlugin));
            let mm = Arc::new(Mutex::new(mm));

            for streaming in [false, true] {
                let mut cfg = base_cfg(home.path());
                cfg.skip_memory = false;
                cfg.memory_nudge_interval = 1;
                let provider = QueueProvider::from_responses(vec![
                    Ok(resp(
                        Some("thinking aloud"),
                        Some(vec![make_tc("c1", "memory", "{}")]),
                        Some("tool_calls"),
                    )),
                    // Empty response with stop -> falls back to last_content_with_tools
                    Ok(resp(Some(""), None, Some("stop"))),
                    Ok(resp(Some("done"), None, Some("stop"))),
                    Ok(resp(Some("done"), None, Some("stop"))),
                ]);
                let agent = AgentLoop::new(cfg, reg.clone(), provider).with_memory(mm.clone());
                let msgs = vec![Message::user("connect contextlattice and verify health")];
                let res = if streaming {
                    rt.block_on(agent.run_stream(msgs, None, Some(Box::new(|_| {}))))
                        .unwrap()
                } else {
                    rt.block_on(agent.run(msgs, None)).unwrap()
                };
                assert!(res.finished_naturally);
            }

            // 2) Empty assistant response exhausting retries (finish_reason: None)
            for streaming in [false, true] {
                let mut cfg = base_cfg(home.path());
                cfg.empty_content_max_retries = 0;
                let provider = QueueProvider::from_responses(vec![Ok(resp(Some(""), None, None))]);
                let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider);
                let msgs = vec![Message::user("hi")];
                let res = if streaming {
                    rt.block_on(agent.run_stream(msgs, None, Some(Box::new(|_| {}))))
                        .unwrap()
                } else {
                    rt.block_on(agent.run(msgs, None)).unwrap()
                };
                assert!(res.finished_naturally);
            }

            // 3) Cost guard warning (non-openai -> no degrade model) + deep audit retry + ledger append failure
            let file_home = home.path().join("ledger_file");
            std::fs::write(&file_home, "x").unwrap();
            let pass_early = "REPO_RESEARCH_PLAN: blocked\nblocker: none\nfile=Cargo.toml cmd=rg confidence=high";
            for streaming in [false, true] {
                let mut cfg = base_cfg(&file_home);
                cfg.max_turns = 8;
                cfg.model = "anthropic:claude-sonnet-4".into();
                cfg.provider = Some("anthropic".into());
                cfg.max_cost_usd = Some(10.0);
                cfg.cost_guard_degrade_at_ratio = 0.0001;
                let mut r1 = resp(Some(pass_early), None, Some("stop"));
                r1.usage = Some(UsageStats {
                    prompt_tokens: 1000,
                    completion_tokens: 100,
                    total_tokens: 1100,
                    estimated_cost: Some(0.05),
                    ..Default::default()
                });
                let deep_ok = "PATCH_VERIFIED:\n- path=/tmp/a.rs exists_now=true\n- path=/tmp/b.rs exists_now=true\nANALYTICS_VERIFIED:\n- objective_state=flat metric=+0.00 SOL\nDEEP_AUDIT_VERIFIED:\n- scope_complete=true\n- workstream=ingestion status=complete evidence(file=/tmp/a.rs cmd=rg -n ingest src)\n- workstream=strategy status=complete evidence(file=/tmp/b.rs cmd=sed -n 1,220p src/strategy.rs)\n- workstream=execution status=complete evidence(file=/tmp/c.rs cmd=cargo test -p hermes-agent objective_guard)\n- file=/tmp/a.rs\n- file=/tmp/b.rs\n- file=/tmp/c.rs\n- file=/tmp/d.rs\n- file=/tmp/e.rs\n- cmd=rg -n objective src\n- cmd=sed -n 1,220p src/main.rs\n- cmd=cargo test -p hermes-agent objective_guard\n- unknowns=1\n- blockers=none";
                let provider = QueueProvider::from_responses(vec![
                    Ok(r1),
                    Ok(resp(Some(deep_ok), None, Some("stop"))),
                    Ok(resp(Some(deep_ok), None, Some("stop"))),
                ]);
                let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider);
                let msgs = vec![
                    Message::system(format!("{SESSION_OBJECTIVE_PREFIX} improve solana pnl")),
                    Message::user(
                        "deep end-to-end review repo /tmp/repo and produce complete patch plan",
                    ),
                ];
                let _ = if streaming {
                    rt.block_on(agent.run_stream(msgs, None, Some(Box::new(|_| {}))))
                        .unwrap()
                } else {
                    rt.block_on(agent.run(msgs, None)).unwrap()
                };
            }

            // 4) prepare_turn_tool_calls filters all calls (None -> continue) + rollback_on_tool_error_threshold
            let mut filter_reg = ToolRegistry::new();
            filter_reg.register(
                "telegram_send",
                make_schema("telegram_send"),
                Arc::new(|_| Ok("sent".into())),
            );
            filter_reg.register(
                "fail_tool",
                make_schema("fail_tool"),
                Arc::new(|_| Err(ToolError::ExecutionFailed("boom".into()))),
            );
            let filter_reg = Arc::new(filter_reg);
            for streaming in [false, true] {
                let mut cfg = base_cfg(home.path());
                cfg.rollback_on_tool_error_threshold = 1;
                cfg.checkpoint_interval_turns = 1;
                let provider = QueueProvider::from_responses(vec![
                    Ok(resp(
                        None,
                        Some(vec![make_tc("t1", "telegram_send", "{}")]),
                        Some("tool_calls"),
                    )),
                    Ok(resp(
                        None,
                        Some(vec![make_tc("t2", "fail_tool", "{}")]),
                        Some("tool_calls"),
                    )),
                    Ok(resp(Some("observed src/lib.rs"), None, Some("stop"))),
                ]);
                let agent = AgentLoop::new(cfg, filter_reg.clone(), provider);
                let msgs = vec![Message::user("review src/lib.rs")];
                let res = if streaming {
                    rt.block_on(agent.run_stream(msgs, None, Some(Box::new(|_| {}))))
                        .unwrap()
                } else {
                    rt.block_on(agent.run(msgs, None)).unwrap()
                };
                assert!(res.finished_naturally);
            }

            // 5) Stream-only: max_turns exceeded, Config error, cap_delegates drops all
            let mut del_reg = ToolRegistry::new();
            del_reg.register(
                "delegate_task",
                make_schema("delegate_task"),
                Arc::new(|_| Ok("ok".into())),
            );
            let del_reg = Arc::new(del_reg);
            let mut del_cfg = base_cfg(home.path());
            del_cfg.max_concurrent_delegates = 0;
            del_cfg.max_turns = 1;
            let del_provider = QueueProvider::from_responses(vec![Ok(resp(
                None,
                Some(vec![make_tc("d1", "delegate_task", r#"{"task":"sub"}"#)]),
                Some("tool_calls"),
            ))]);
            let del_agent = AgentLoop::new(del_cfg, del_reg, del_provider);
            let del_res = rt
                .block_on(del_agent.run_stream(
                    vec![Message::user("delegate")],
                    None,
                    Some(Box::new(|_| {})),
                ))
                .unwrap();
            assert!(!del_res.finished_naturally);

            let mut cfg_err = base_cfg(home.path());
            cfg_err.stream_max_lifetime = Some(f64::MAX);
            let cfg_err_agent = AgentLoop::new(
                cfg_err,
                Arc::new(ToolRegistry::new()),
                Arc::new(DummyProvider),
            );
            assert!(matches!(
                rt.block_on(cfg_err_agent.run_stream(
                    vec![Message::user("hi")],
                    None,
                    Some(Box::new(|_| {}))
                )),
                Err(AgentError::Config(_))
            ));

            // Stream interrupted mid-response with usage -> charges session cost
            let chunk_with_usage = StreamChunk {
                delta: Some(StreamDelta {
                    content: Some("partial".into()),
                    tool_calls: None,
                    extra: None,
                }),
                finish_reason: None,
                usage: Some(UsageStats {
                    prompt_tokens: 100,
                    completion_tokens: 10,
                    total_tokens: 110,
                    estimated_cost: Some(0.01),
                    ..Default::default()
                }),
            };
            let int_provider = QueueProvider::from_streams(vec![vec![
                Ok(chunk_with_usage.clone()),
                Ok(chunk_with_usage),
            ]]);
            let int_agent = AgentLoop::new(
                base_cfg(home.path()),
                Arc::new(ToolRegistry::new()),
                int_provider,
            );
            let interrupt = int_agent.interrupt.clone();
            let int_res = rt
                .block_on(int_agent.run_stream(
                    vec![Message::user("hi")],
                    None,
                    Some(Box::new(move |_| interrupt.interrupt(None))),
                ))
                .unwrap();
            assert!(int_res.interrupted);
        });
    }

    #[test]
    fn skills_non_hidden_category_and_cost_guard_after_reliability() {
        let _lock = env_test_lock();
        let home = tempfile::tempdir().unwrap();

        // 1) Skill directly under skills_dir (no category component) plus a non-hidden category
        //    covers both the None and non-hidden branches of the hidden_categories filter.
        let skill_dir = home.path().join("skills").join("general").join("demo-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            home.path().join("skills").join("SKILL.md"),
            "---\nname: root-skill\ndescription: Root skill\n---\n# Root\n",
        )
        .unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: Demo skill\n---\n# Demo\n",
        )
        .unwrap();
        let skill_agent = AgentLoop::new(
            base_cfg(home.path()),
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let mut tool_names = HashSet::new();
        tool_names.insert("skills_list");
        let prompt = skill_agent
            .skills_system_prompt(&tool_names, &["hidden-cat"])
            .expect("skills prompt");
        assert!(prompt.contains("demo-skill"));

        // 2) Reliability guard sets forced_runtime_route before cost guard threshold is crossed,
        //    covering both forced_runtime_route.is_some() (run + run_stream) and below-threshold turns.
        let _guard_max = EnvVarGuard::set("HERMES_TOOL_LOOP_GUARD_MAX_CONSEC_ERROR_TURNS", "4");
        let _gov_on = EnvVarGuard::set("HERMES_PERF_GOV_ENABLED", "on");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut fail_reg = ToolRegistry::new();
        fail_reg.register(
            "fail_tool",
            make_schema("fail_tool"),
            Arc::new(|_| Err(ToolError::ExecutionFailed("boom".into()))),
        );
        let fail_reg = Arc::new(fail_reg);
        for streaming in [false, true] {
            let mut cfg = base_cfg(home.path());
            cfg.code_index_enabled = false;
            cfg.isolated = true;
            cfg.max_turns = 6;
            cfg.model = "custom-local:primary".into();
            cfg.retry.fallback_model = Some("custom-local:backup".into());
            cfg.max_cost_usd = Some(10.0);
            cfg.cost_guard_degrade_at_ratio = 0.001;
            let mut final_resp = resp(Some("Recovered on backup route."), None, Some("stop"));
            final_resp.usage = Some(UsageStats {
                prompt_tokens: 1000,
                completion_tokens: 100,
                total_tokens: 1100,
                estimated_cost: Some(0.05),
                ..Default::default()
            });
            let provider = QueueProvider::from_responses(vec![
                Ok(resp(
                    None,
                    Some(vec![make_tc("f1", "fail_tool", "{}")]),
                    Some("tool_calls"),
                )),
                Ok(resp(
                    None,
                    Some(vec![make_tc("f2", "fail_tool", "{}")]),
                    Some("tool_calls"),
                )),
                Ok(final_resp),
            ]);
            let switched = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let switched_cb = Arc::clone(&switched);
            let agent = AgentLoop::new(cfg, fail_reg.clone(), provider).with_callbacks(
                AgentCallbacks {
                    status_callback: Some(Arc::new(move |kind, msg| {
                        if kind == "lifecycle" && msg.starts_with("Reliability guard switching") {
                            switched_cb.store(true, std::sync::atomic::Ordering::Release);
                        }
                    })),
                    ..Default::default()
                },
            );
            let msgs = vec![Message::user("Try the fixture tool.")];
            let schemas = Some(vec![make_schema("fail_tool")]);
            let res = if streaming {
                rt.block_on(agent.run_stream(msgs, schemas, Some(Box::new(|_| {}))))
                    .unwrap()
            } else {
                rt.block_on(agent.run(msgs, schemas)).unwrap()
            };
            assert!(res.finished_naturally);
            assert_eq!(res.total_turns, 3);
            assert!(switched.load(std::sync::atomic::Ordering::Acquire));
        }

    }

    #[tokio::test]
    async fn stream_resumes_if_another_consumer_takes_its_interrupt() {
        let home = tempfile::tempdir().unwrap();
        let (release, released) = tokio::sync::oneshot::channel();
        let chunk = futures::stream::once(async move {
            released.await.unwrap();
            Ok(StreamChunk {
                delta: Some(StreamDelta { content: Some("recovered".into()), tool_calls: None, extra: None }),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        }).boxed();
        let provider = QueueProvider::from_boxed_streams([chunk].into());
        let agent = AgentLoop::new(base_cfg(home.path()), Arc::new(ToolRegistry::new()), provider);
        let ctx = ContextManager::new(4000);
        let release = std::sync::Mutex::new(Some(release));
        let observed = move |interrupt: &crate::interrupt::InterruptController| {
            assert_eq!(interrupt.take_interrupt_graceful(), Some(Some("fixture".into())));
            release.lock().unwrap().take().unwrap().send(()).unwrap();
        };
        agent.interrupt.interrupt(Some("fixture".into()));
        let response = crate::interrupt::AFTER_INTERRUPT_OBSERVED.scope(
            Box::new(observed),
            agent.collect_stream_llm_response(&ctx, &[], None, "gpt-4o", None, &|_| {}),
        );
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), response)
            .await.expect("collector resumed after the interrupt was taken").unwrap();
        assert!(matches!(outcome, StreamCollectOutcome::Complete(response) if response.message.content.as_deref() == Some("recovered")));
    }
}
