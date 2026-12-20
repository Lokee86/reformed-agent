mod coverage_agent_loop_part5 {
    use super::coverage_agent_loop::{
        base_cfg, make_schema, make_tc, poisoned_mutex, resp, with_trace, QueueProvider,
    };
    use super::*;
    use hermes_core::{StreamDelta, ToolCallDelta};

    #[test]
    fn prompt_and_run_additional_edge_branches() {
        let _lock = env_test_lock();
        let home = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let mut p_cfg = base_cfg(home.path());
        p_cfg.personality = Some("   ".into());
        let p_agent = AgentLoop::new(
            p_cfg,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let _ = p_agent.build_system_prompt("", &[], "gpt-4o");

        let ctx = ContextManager::new(4000);
        let tools = vec![make_schema("echo")];

        with_trace(|| {
            // Fallback model equals current model -> skips fallback retry
            {
                let _same = EnvVarGuard::set("HERMES_TOOL_PAYLOAD_FALLBACK_MODEL", "openai/gpt-4o");
                let mut n_cfg = base_cfg(home.path());
                n_cfg.model = "nous:openai/gpt-4o".into();
                n_cfg.provider = Some("nous".into());
                n_cfg.retry.max_retries = 0;
                let same_provider = QueueProvider::from_responses(vec![
                    Err(AgentError::LlmApi(
                        "invalid_request_error: tools schema invalid".into(),
                    )),
                    Ok(resp(Some("no-tools-ok"), None, Some("stop"))),
                ]);
                let same_agent =
                    AgentLoop::new(n_cfg, Arc::new(ToolRegistry::new()), same_provider);
                let r = rt
                    .block_on(same_agent.call_llm_with_retry(&ctx, &tools, None, None))
                    .unwrap();
                assert_eq!(r.message.content.as_deref(), Some("no-tools-ok"));
            }

            // Route builds (local ollama HTTP 429) -> hits Some(rt) credential_pool_for_route
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = std::thread::spawn(move || {
                if let Ok((mut s, _)) = listener.accept() {
                    use std::io::{Read, Write};
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 10\r\n\r\nrate limit",
                    );
                }
            });
            let mut o_cfg = base_cfg(home.path());
            o_cfg.model = "openai:gpt-4o-mini".into();
            o_cfg.retry.max_retries = 0;
            o_cfg.retry.fallback_model = None;
            o_cfg.retry.fallback_models.clear();
            let o_agent = AgentLoop::new(
                o_cfg,
                Arc::new(ToolRegistry::new()),
                Arc::new(DummyProvider),
            );
            let mut o_route = o_agent.turn_route_cost_guard("ollama:llama3".into());
            o_route.provider = Some("ollama".into());
            o_route.base_url = Some(format!("http://{addr}/v1"));
            let _ = rt.block_on(o_agent.call_llm_with_retry(&ctx, &[], Some(&o_route), None));
            let _ = srv.join();

            // Stream chunk: thinking without callback + ToolCallDelta with function: None
            let no_cb_stream = QueueProvider::from_streams(vec![vec![Ok(StreamChunk {
                delta: Some(StreamDelta {
                    content: Some("ok".into()),
                    tool_calls: Some(vec![ToolCallDelta {
                        index: 0,
                        id: Some("id-only".into()),
                        function: None,
                    }]),
                    extra: Some(json!({"thinking": "silent"})),
                }),
                finish_reason: Some("stop".into()),
                usage: None,
            })]]);
            let no_cb_agent = AgentLoop::new(
                base_cfg(home.path()),
                Arc::new(ToolRegistry::new()),
                no_cb_stream,
            );
            assert!(rt
                .block_on(no_cb_agent.collect_stream_llm_response(
                    &ctx,
                    &[],
                    None,
                    "gpt-4o",
                    None,
                    &|_| {},
                ))
                .is_ok());

            // Stream unauthorized error when OAuth retry declines -> falls through line 1134
            let unauth_stream = QueueProvider::from_streams(vec![vec![Err(AgentError::LlmApi(
                "401 Unauthorized".into(),
            ))]]);
            let unauth_agent = AgentLoop::new(
                base_cfg(home.path()),
                Arc::new(ToolRegistry::new()),
                unauth_stream,
            );
            assert!(rt
                .block_on(unauth_agent.collect_stream_llm_response(
                    &ctx,
                    &[],
                    None,
                    "gpt-4o",
                    None,
                    &|_| {},
                ))
                .is_err());

            // LSP context note + rollback without checkpoint + poisoned evolution_counters (both run & run_stream)
            let src_dir = home.path().join("src");
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::write(src_dir.join("demo.rs"), "pub fn hello_cov() {}\n").unwrap();
            let _cwd = EnvVarGuard::set("TERMINAL_CWD", home.path().to_str().unwrap());

            let mut reg = ToolRegistry::new();
            reg.register(
                "memory",
                make_schema("memory"),
                Arc::new(|_| Ok("ok".into())),
            );
            reg.register(
                "read_file",
                make_schema("read_file"),
                Arc::new(|_| Ok("src/demo.rs: pub fn hello_cov() {}".into())),
            );
            reg.register(
                "fail_tool",
                make_schema("fail_tool"),
                Arc::new(|_| Err(ToolError::ExecutionFailed("boom".into()))),
            );
            let reg = Arc::new(reg);

            for streaming in [false, true] {
                let mut cfg = base_cfg(home.path());
                cfg.code_index_enabled = true;
                cfg.lsp_context_enabled = true;
                cfg.rollback_on_tool_error_threshold = 1;
                cfg.checkpoint_interval_turns = 0;
                cfg.memory_nudge_interval = 1;
                let provider = QueueProvider::from_responses(vec![
                    Ok(resp(
                        None,
                        Some(vec![
                            make_tc("r1", "read_file", r#"{"path":"src/demo.rs"}"#),
                            make_tc("f1", "fail_tool", "{}"),
                        ]),
                        Some("tool_calls"),
                    )),
                    Ok(resp(Some("done"), None, Some("stop"))),
                ]);
                let mut agent = AgentLoop::new(cfg, reg.clone(), provider);
                agent.evolution_counters = poisoned_mutex(EvolutionCounters::default());
                let msgs = vec![Message::user("check demo")];
                let res = if streaming {
                    rt.block_on(agent.run_stream(msgs, None, Some(Box::new(|_| {}))))
                        .unwrap()
                } else {
                    rt.block_on(agent.run(msgs, None)).unwrap()
                };
                assert!(res.finished_naturally);
            }

            // Interrupted stream with unlisted model -> estimate_usage_cost_usd returns None
            let chunk = StreamChunk {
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
                    estimated_cost: None,
                    ..Default::default()
                }),
            };
            let int_provider =
                QueueProvider::from_streams(vec![vec![Ok(chunk.clone()), Ok(chunk)]]);
            let mut int_cfg = base_cfg(home.path());
            int_cfg.model = "unlisted-local-model".into();
            let int_agent = AgentLoop::new(int_cfg, Arc::new(ToolRegistry::new()), int_provider);
            let interrupt = int_agent.interrupt.clone();
            let int_res = rt
                .block_on(int_agent.run_stream(
                    vec![Message::user("hi")],
                    None,
                    Some(Box::new(move |_| interrupt.interrupt(None))),
                ))
                .unwrap();
            assert!(int_res.interrupted);

            // Deep-audit objective guard + objective runtime ledger append failure (both run & run_stream)
            let ledger_home = tempfile::tempdir().unwrap();
            std::fs::write(ledger_home.path().join("alpha"), "not-a-dir").unwrap();
            let deep_reply = [
                "PATCH_VERIFIED:",
                "- path=/tmp/a.rs exists_now=true",
                "- path=/tmp/b.rs exists_now=true",
                "ANALYTICS_VERIFIED:",
                "- objective_state=flat metric=+0.00 SOL",
                "DEEP_AUDIT_VERIFIED:",
                "- scope_complete=true",
                "- workstream=ingestion status=complete evidence(file=/tmp/a.rs cmd=rg -n ingest src)",
                "- workstream=strategy status=complete evidence(file=/tmp/b.rs cmd=sed -n 1,220p src/strategy.rs)",
                "- workstream=execution status=complete evidence(file=/tmp/c.rs cmd=cargo test -p hermes-agent)",
                "- file=/tmp/a.rs",
                "- file=/tmp/b.rs",
                "- file=/tmp/c.rs",
                "- file=/tmp/d.rs",
                "- file=/tmp/e.rs",
                "- cmd=rg -n objective src",
                "- cmd=sed -n 1,220p src/main.rs",
                "- cmd=cargo test -p hermes-agent",
                "- unknowns=1",
                "- blockers=none",
            ]
            .join("\n");
            for streaming in [false, true] {
                let mut cfg = base_cfg(ledger_home.path());
                cfg.stored_system_prompt = Some(format!(
                    "{SESSION_OBJECTIVE_PREFIX}Exponentiate Solana wallet via trading."
                ));
                if streaming {
                    cfg.max_turns = 0;
                }
                let agent = AgentLoop::new(
                    cfg,
                    Arc::new(ToolRegistry::new()),
                    QueueProvider::from_responses(vec![Ok(resp(
                        Some(&deep_reply),
                        None,
                        Some("stop"),
                    ))]),
                );
                let msgs = vec![
                    Message::user("deep end-to-end review repo /tmp/algotraderv2_rust and produce complete patch plan"),
                ];
                let res = if streaming {
                    rt.block_on(agent.run_stream(msgs, None, Some(Box::new(|_| {}))))
                        .unwrap()
                } else {
                    rt.block_on(agent.run(msgs, None)).unwrap()
                };
                assert!(res.finished_naturally);
            }
        });
    }
}
