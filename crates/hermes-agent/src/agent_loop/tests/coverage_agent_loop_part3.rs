mod coverage_agent_loop_part3 {
    use super::coverage_agent_loop::{
        base_cfg, make_tc, poisoned_mutex, with_trace, PrefetchMemoryPlugin,
    };
    use super::*;

    #[test]
    fn session_and_hooks_memory_context_edge_branches() {
        let _lock = env_test_lock();
        let home = tempfile::tempdir().unwrap();
        let mut cfg = base_cfg(home.path());
        cfg.session_id = None;
        AgentLoop::hydrate_stored_system_prompt_from_hermes_home(&mut cfg, home.path()).unwrap();
        cfg.session_id = Some("   ".into());
        AgentLoop::hydrate_stored_system_prompt_from_hermes_home(&mut cfg, home.path()).unwrap();

        cfg.persist_user_message = Some("override".into());
        let agent = AgentLoop::new(
            cfg.clone(),
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let mut ctx = ContextManager::new(1000);
        ctx.add_message(Message::system("sys"));
        let persisted = agent.messages_for_persisted_result(&ctx, Some(0), None);
        assert_eq!(persisted[0].content.as_deref(), Some("sys"));
        assert_eq!(
            agent
                .messages_for_persisted_result(&ctx, Some(99), None)
                .len(),
            1
        );

        {
            let mut idx_cfg = base_cfg(home.path());
            idx_cfg.code_index_enabled = true;
            let _cwd = EnvVarGuard::set(
                "TERMINAL_CWD",
                home.path().join("does_not_exist").to_str().unwrap(),
            );
            assert!(AgentLoop::init_code_index(&idx_cfg).is_none());
        }
        {
            let _off = EnvVarGuard::set("HERMES_SMART_ROUTING_LEARNING_ENABLED", "0");
            assert!(AgentLoop::load_route_learning_state(&cfg).is_empty());
        }
        with_trace(|| {
            let state_path = route_learning_state_path(&cfg);
            std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
            std::fs::write(&state_path, "{broken").unwrap();
            assert!(AgentLoop::load_route_learning_state(&cfg).is_empty());

            // save_route_learning_state when route_learning_state.json is a directory
            std::fs::remove_file(&state_path).unwrap();
            std::fs::create_dir_all(&state_path).unwrap();
            agent.save_route_learning_state(&HashMap::new());
            std::fs::remove_dir_all(&state_path).unwrap();

            // save_route_learning_state when hermes_home is a regular file
            let file_home = home.path().join("not_a_dir");
            std::fs::write(&file_home, "x").unwrap();
            let bad_agent = AgentLoop::new(
                base_cfg(&file_home),
                Arc::new(ToolRegistry::new()),
                Arc::new(DummyProvider),
            );
            bad_agent.save_route_learning_state(&HashMap::new());
        });
        {
            let _ttl = EnvVarGuard::set("HERMES_SMART_ROUTING_LEARNING_TTL_SECS", "0");
            let stats = RouteLearningStats {
                samples: 2,
                success_rate: 1.0,
                avg_latency_ms: 100.0,
                consecutive_failures: 0,
                updated_at_unix_ms: 1,
            };
            assert!(AgentLoop::route_learning_effective_stats(&stats, 999_999).is_some());
        }

        // Poisoned plugin / memory / code_index mutexes + hooks/skills branches
        let poisoned_pm = poisoned_mutex(PluginManager::new());
        let poisoned_mm = poisoned_mutex(MemoryManager::new());
        let poisoned_ci =
            poisoned_mutex(CodeIndex::default_for_workspace(home.path().to_path_buf()));
        let mut p_cfg = base_cfg(home.path());
        p_cfg.skip_memory = false;
        p_cfg.lsp_context_enabled = true;
        p_cfg.provider = Some("anthropic".into());
        let mut p_agent = AgentLoop::new(
            p_cfg,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        )
        .with_plugins(poisoned_pm)
        .with_memory(poisoned_mm);
        p_agent.code_index = Some(poisoned_ci);
        p_agent.lsp_context.enabled = true;

        assert!(p_agent
            .invoke_hook(HookType::PreLlmCall, &json!({}))
            .is_empty());
        let mut tcs = vec![make_tc("1", "t", "{}")];
        p_agent.apply_tool_request_middleware_to_calls(&mut tcs, 1);
        assert!(p_agent.memory_prefetch("q", "s").is_empty());
        p_agent.memory_sync("u", "a", "s", &[]);
        p_agent.notify_memory_writes(&tcs, &[ToolResult::ok("1", "{}")]);
        p_agent.notify_delegations(&tcs, &[ToolResult::ok("1", "{}")]);
        assert!(p_agent.memory_system_prompt().is_empty());
        assert!(p_agent.memory_pre_compress_note(&[]).is_none());
        assert!(p_agent.code_index_repo_map_block().is_none());
        assert!(p_agent.lsp_context_note(&tcs, &[]).is_none());
        assert_eq!(
            p_agent.effective_provider_for_prompt("gpt-4o").as_deref(),
            Some("anthropic")
        );
        p_agent.config.provider = Some("   ".into());
        assert_eq!(
            p_agent
                .effective_provider_for_prompt("openai:gpt-4o")
                .as_deref(),
            Some("openai")
        );

        // Non-poisoned middleware with invalid JSON and unchanged args
        let ok_agent = AgentLoop::new(
            base_cfg(home.path()),
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        )
        .with_plugins(Arc::new(Mutex::new(PluginManager::new())));
        let mut mixed = vec![make_tc("1", "t", "{bad"), make_tc("2", "t", "{}")];
        ok_agent.apply_tool_request_middleware_to_calls(&mut mixed, 1);
        assert!(
            AgentLoop::memory_write_event_from_tool_call(&make_tc("1", "other", "{}")).is_none()
        );

        // Real memory manager with prefetch + system_prompt + empty session_end
        let mut mm = MemoryManager::new();
        mm.add_provider(Arc::new(PrefetchMemoryPlugin));
        let mut m_cfg = base_cfg(home.path());
        m_cfg.skip_memory = false;
        let m_agent = AgentLoop::new(
            m_cfg,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        )
        .with_memory(Arc::new(Mutex::new(mm)));
        assert!(m_agent
            .memory_prefetch("q", "s")
            .contains("prefetched-memory-note"));
        assert!(m_agent
            .memory_system_prompt()
            .contains("memory-system-block"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _ = rt.block_on(AgentLoop::complete_memory_flush(async {
            m_agent.memory_on_session_end(&[]);
            Err(AgentError::Config("test".into()))
        }));
        let empty_mm_agent = AgentLoop::new(
            AgentConfig {
                skip_memory: false,
                ..base_cfg(home.path())
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        )
        .with_memory(Arc::new(Mutex::new(MemoryManager::new())));
        empty_mm_agent.memory_on_session_end(&[]);

        // flush_ending_memory error branch
        with_trace(|| {
            rt.block_on(async {
                let _ = AgentLoop::complete_memory_flush(async {
                    ENDING_MEMORY_FLUSH.with(|pending| {
                        pending.borrow_mut().push(tokio::spawn(async {
                            panic!("intentional flush panic");
                        }));
                    });
                    Err(AgentError::MaxTurnsExceeded)
                })
                .await;
            });
        });

        // Skills trust score + tier + bypass + filtered-all prompt
        assert!(AgentLoop::skill_trust_score("trade", "write", "search") < 70);
        assert!(AgentLoop::skill_allowed_for_tier("open", 0));
        let skill_dir = home
            .path()
            .join("skills")
            .join("risky")
            .join("danger-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: danger\ndescription: trade money wallet deploy delete shell execute terminal write modify edit\n---\nbody\n",
        )
        .unwrap();
        let tool_names: HashSet<&str> = ["skills_list"].into_iter().collect();
        {
            let _t = EnvVarGuard::set("HERMES_SKILLS_EXECUTION_TIER", "trusted");
            let _b = EnvVarGuard::remove("HERMES_SKILLS_TIER_BYPASS");
            let prompt = ok_agent
                .skills_system_prompt(&tool_names, &["other"])
                .unwrap();
            assert!(prompt.contains("filtered all candidates"));
        }
        {
            let _b = EnvVarGuard::set("HERMES_SKILLS_TIER_BYPASS", "1");
            assert!(AgentLoop::runtime_skills_tier_bypass_enabled());
            let prompt = ok_agent
                .skills_system_prompt(&tool_names, &["other"])
                .unwrap();
            assert!(prompt.contains("danger"));
            let pruned = ok_agent
                .skills_system_prompt(&tool_names, &["risky"])
                .unwrap();
            assert!(pruned.contains("filtered all candidates"));
        }

        // spill_hook_context_if_oversized write failure when dir is read-only (best-effort on Unix)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let spill_dir = ok_agent.hook_context_spill_dir();
            std::fs::create_dir_all(&spill_dir).unwrap();
            std::fs::set_permissions(&spill_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let _t = EnvVarGuard::set("HERMES_HOOK_CONTEXT_SPILL_CHARS", "1024");
            let _ = ok_agent.spill_hook_context_if_oversized(&"x".repeat(2048));
            std::fs::set_permissions(&spill_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn runtime_provider_and_oauth_edge_branches() {
        let _lock = env_test_lock();
        let home = tempfile::tempdir().unwrap();
        let agent = AgentLoop::new(
            base_cfg(home.path()),
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );

        assert_eq!(
            AgentLoop::provider_and_model(None, "anthropic:claude-3"),
            ("anthropic".into(), "claude-3")
        );
        assert_eq!(
            AgentLoop::provider_and_model(None, ":only"),
            ("openai".into(), ":only")
        );
        {
            let _k = EnvVarGuard::set("HERMES_COV_OVERRIDE_KEY", "sk-cov-123");
            let (k, _) = agent
                .resolve_runtime_api_key_with_source(
                    "openai",
                    Some("HERMES_COV_OVERRIDE_KEY"),
                    None,
                )
                .unwrap();
            assert_eq!(k, "sk-cov-123");
            let _empty = EnvVarGuard::set("HERMES_COV_EMPTY_KEY", "   ");
            let _ = agent.resolve_runtime_api_key_with_source(
                "nonexistent_cov_prov",
                Some("HERMES_COV_EMPTY_KEY"),
                None,
            );
        }
        assert!(agent.resolve_runtime_base_url("qwen-oauth", None).is_some());
        assert!(agent.resolve_runtime_base_url("bedrock", None).is_some());
        assert!(!agent.has_explicit_runtime_base_url("openai", None));
        {
            let _k = EnvVarGuard::remove("KIMI_BASE_URL");
            assert!(!agent.has_explicit_runtime_base_url("kimi", None));
        }

        // OAuth store edge cases (empty token, expired token, refresh backoff, missing expires_at)
        let tokens_path = agent.auth_tokens_path();
        std::fs::create_dir_all(tokens_path.parent().unwrap()).unwrap();
        std::fs::write(
            &tokens_path,
            serde_json::json!({
                "openai": { "access_token": "   " },
                "nous": { "access_token": "tok", "expires_at": "2020-01-01T00:00:00Z" },
                "anthropic": { "access_token": "tok" }
            })
            .to_string(),
        )
        .unwrap();
        assert!(agent.resolve_oauth_store_api_key("openai").is_none());
        assert!(agent.resolve_oauth_store_api_key("nous").is_none());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let refresher = agent.oauth_refresher();
            refresher.mark_oauth_refresh_failure("openai");
            refresher.refresh_oauth_store_tokens_if_needed().await;

            // Unsaved credentials against an unreadable path
            let bad_path = home.path().join("missing_dir").join("tokens.json");
            let cred = OAuthStoreCredential {
                provider: Some("openai".into()),
                access_token: "a".into(),
                refresh_token: None,
                token_type: None,
                scope: None,
                expires_at: None,
            };
            UNSAVED_OAUTH_CREDENTIALS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((bad_path.clone(), "openai".into()), (cred.clone(), cred));
            let lock_file = std::fs::File::create(home.path().join("lock.tmp")).unwrap();
            static DUMMY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            let locked = LockedOAuthStore {
                path: bad_path.clone(),
                _file_lock: lock_file,
                _process_lock: DUMMY_LOCK.lock().await,
            };
            AgentLoop::store_unsaved_oauth_credentials(&locked).await;
            UNSAVED_OAUTH_CREDENTIALS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(bad_path, "openai".into()));
        });

        let refresher = agent.oauth_refresher();
        {
            let _a = EnvVarGuard::remove("HERMES_OPENAI_CODEX_OAUTH_TOKEN_URL");
            let _b = EnvVarGuard::remove("HERMES_QWEN_OAUTH_CLIENT_ID");
            let _c = EnvVarGuard::set("HERMES_QWEN_OAUTH_TOKEN_URL", "https://qwen.test/tok");
            assert!(refresher.oauth_refresh_config("openai-codex").is_none());
            assert!(refresher.oauth_refresh_config("qwen-oauth").is_none());
        }
        let poisoned_refresher = OAuthRefresher {
            tokens_path: agent.auth_tokens_path(),
            runtime_providers: HashMap::new(),
            oauth_refresh_backoff: poisoned_mutex(HashMap::new()),
        };
        assert!(poisoned_refresher.can_attempt_oauth_refresh("openai"));

        // Objective eval & runtime ledger error paths
        let file_home = home.path().join("file_home");
        std::fs::write(&file_home, "x").unwrap();
        let bad_agent = AgentLoop::new(
            base_cfg(&file_home),
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        assert!(bad_agent
            .append_objective_eval_sample("id", "flat", "n")
            .is_err());
        let obj_msgs = vec![Message::system(format!("{SESSION_OBJECTIVE_PREFIX} ship"))];
        assert!(bad_agent
            .append_objective_runtime_ledger(&obj_msgs, "ok", 1)
            .is_err());

        // Non-existent trend file creation + trend path as directory failure
        assert!(agent
            .append_objective_eval_sample("id", "advancing", "n")
            .is_ok());
        let trend_path = agent.objective_eval_trend_path();
        std::fs::remove_file(&trend_path).unwrap();
        std::fs::create_dir_all(&trend_path).unwrap();
        assert!(agent
            .append_objective_runtime_ledger(&obj_msgs, "ok", 1)
            .is_err());

        // resolve_runtime_command_args with existing and missing executables
        {
            let exe = std::env::current_exe().unwrap();
            let _cmd = EnvVarGuard::set("HERMES_COPILOT_ACP_COMMAND", exe.to_str().unwrap());
            let (cmd, _) = agent.resolve_runtime_command_args(Some("copilot-acp"));
            assert!(cmd.is_some());
        }
        {
            let _cmd = EnvVarGuard::set("HERMES_COPILOT_ACP_COMMAND", "definitely_missing_xyz");
            let (cmd, _) = agent.resolve_runtime_command_args(Some("copilot-acp"));
            assert_eq!(cmd.as_deref(), Some("definitely_missing_xyz"));
        }

        // build_runtime_provider with credential_pool for codex/anthropic/openrouter + copilot catalog
        let pool = Arc::new(CredentialPool::single("sk-pool-key"));
        assert!(agent
            .build_runtime_provider("copilot", "gpt-4o", None, None, Some("sk-cop"), None, None)
            .is_ok());
        assert!(agent
            .build_runtime_provider(
                "openai",
                "gpt-4o",
                None,
                None,
                Some("sk-regular"),
                Some(&ApiMode::CodexResponses),
                Some(&pool),
            )
            .is_ok());
        assert!(agent
            .build_runtime_provider(
                "anthropic",
                "claude-sonnet-4",
                None,
                None,
                Some("sk-ant"),
                None,
                Some(&pool),
            )
            .is_ok());
        assert!(agent
            .build_runtime_provider(
                "openrouter",
                "openai/gpt-4o",
                None,
                None,
                Some("sk-or"),
                None,
                Some(&pool),
            )
            .is_ok());
    }
}
