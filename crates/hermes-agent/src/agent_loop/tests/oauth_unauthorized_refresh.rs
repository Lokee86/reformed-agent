    /// A provider that answers 401 to every key but `accepted`, sending the
    /// key it holds the way a real provider's `replace_credential` does.
    struct UnauthorizedUntilRefreshed {
        key: Mutex<String>,
        accepted: &'static str,
        refusal: &'static str,
        /// Streamed before a refusal, as output already delivered.
        lead: Option<StreamChunk>,
        sent_keys: Mutex<Vec<String>>,
    }

    impl UnauthorizedUntilRefreshed {
        fn new(key: &str, accepted: &'static str) -> Arc<Self> {
            Self::refusing(key, accepted, "API error 401 Unauthorized: invalid x-api-key")
        }

        fn refusing(key: &str, accepted: &'static str, refusal: &'static str) -> Arc<Self> {
            Self::build(key, accepted, refusal, None)
        }

        fn streaming_before_refusal(key: &str, accepted: &'static str, lead: StreamChunk) -> Arc<Self> {
            Self::build(key, accepted, "API error 401 Unauthorized: invalid x-api-key", Some(lead))
        }

        fn build(
            key: &str,
            accepted: &'static str,
            refusal: &'static str,
            lead: Option<StreamChunk>,
        ) -> Arc<Self> {
            Arc::new(Self {
                key: Mutex::new(key.to_string()),
                accepted,
                refusal,
                lead,
                sent_keys: Mutex::new(Vec::new()),
            })
        }

        fn send(&self) -> Result<(), AgentError> {
            let key = self.key.lock().expect("key lock").clone();
            self.sent_keys.lock().expect("sent lock").push(key.clone());
            if key == self.accepted {
                Ok(())
            } else {
                Err(AgentError::LlmApi(self.refusal.to_string()))
            }
        }

        fn sent_keys(&self) -> Vec<String> {
            self.sent_keys.lock().expect("sent lock").clone()
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for UnauthorizedUntilRefreshed {
        async fn chat_completion(
            &self,
            _: &[Message],
            _: &[ToolSchema],
            _: Option<u32>,
            _: Option<f64>,
            _: Option<&str>,
            _: Option<&serde_json::Value>,
        ) -> Result<hermes_core::LlmResponse, AgentError> {
            self.send()?;
            Ok(hermes_core::LlmResponse {
                message: Message::assistant("ok"),
                usage: None,
                model: "claude-test".to_string(),
                finish_reason: Some("stop".to_string()),
            })
        }

        fn chat_completion_stream(
            &self,
            _: &[Message],
            _: &[ToolSchema],
            _: Option<u32>,
            _: Option<f64>,
            _: Option<&str>,
            _: Option<&serde_json::Value>,
        ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
            let chunks = match self.send() {
                Ok(()) => vec![
                    Ok(stream_chunk_content("ok")),
                    Ok(StreamChunk {
                        delta: None,
                        finish_reason: Some("stop".to_string()),
                        usage: None,
                    }),
                ],
                Err(e) => self.lead.clone().map(Ok).into_iter().chain([Err(e)]).collect(),
            };
            futures::stream::iter(chunks).boxed()
        }

        fn active_credential(&self) -> Option<String> {
            Some(self.key.lock().expect("key lock").clone())
        }

        fn credential_from_oauth_store(&self) -> bool {
            true
        }

        fn replace_credential(&self, credential: &str) -> bool {
            *self.key.lock().expect("key lock") = credential.to_string();
            true
        }
    }

    /// A Hermes home whose `tokens.json` holds an unexpired Anthropic OAuth
    /// token, and a token endpoint that mints `new-access` for it.
    async fn anthropic_oauth_fixture(
        stored_access: &str,
    ) -> (tempfile::TempDir, wiremock::MockServer, AgentConfig) {
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let home = tempfile::tempdir().expect("hermes home");
        let auth_dir = home.path().join("auth");
        std::fs::create_dir_all(&auth_dir).expect("auth dir");
        let store = serde_json::json!({
            "anthropic": {
                "provider": "anthropic",
                "access_token": stored_access,
                "refresh_token": "old-refresh",
                "token_type": "Bearer",
                "expires_at": "2099-01-01T00:00:00Z"
            }
        });
        std::fs::write(auth_dir.join("tokens.json"), store.to_string()).expect("token store");
        // Present already, as after any earlier refresh, so that tests which
        // make the folder read-only can still take the lock.
        std::fs::write(auth_dir.join("tokens.json.lock"), "").expect("token store lock file");

        // A server of its own: `MockServer::start()` lends pooled servers, which
        // can count a request another test left in flight as one of this test's.
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("refresh_token=old-refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "new-access",
                "refresh_token": "new-refresh",
                "token_type": "Bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        let mut cfg = AgentConfig {
            model: "anthropic:claude-test".to_string(),
            hermes_home: Some(home.path().to_string_lossy().to_string()),
            stream_read_max_retries: 0,
            ..AgentConfig::default()
        };
        cfg.retry.max_retries = 0;
        cfg.runtime_providers.insert(
            "anthropic".to_string(),
            RuntimeProviderConfig {
                oauth_token_url: Some(format!("{}/v1/oauth/token", server.uri())),
                oauth_client_id: Some("test-client".to_string()),
                ..RuntimeProviderConfig::default()
            },
        );
        (home, server, cfg)
    }

    fn stored_anthropic_token(home: &tempfile::TempDir) -> (String, String) {
        let raw = std::fs::read_to_string(home.path().join("auth").join("tokens.json"))
            .expect("read token store");
        let store: serde_json::Value = serde_json::from_str(&raw).expect("token store json");
        let entry = &store["anthropic"];
        (
            entry["access_token"].as_str().unwrap_or_default().to_string(),
            entry["refresh_token"].as_str().unwrap_or_default().to_string(),
        )
    }

    /// Another process's write of the Anthropic entry.
    fn store_anthropic_token(home: &tempfile::TempDir, access: &str, refresh: &str, expires: &str) {
        let store = serde_json::json!({
            "anthropic": {
                "provider": "anthropic",
                "access_token": access,
                "refresh_token": refresh,
                "token_type": "Bearer",
                "expires_at": expires
            }
        });
        std::fs::write(home.path().join("auth").join("tokens.json"), store.to_string())
            .expect("other writer");
    }

    /// Whether `chmod 0o500` actually prevents writes (false when running as Unix `root`).
    #[cfg(unix)]
    fn read_only_folder_blocks_writes() -> bool {
        use std::os::unix::fs::PermissionsExt;
        let probe = tempfile::tempdir().expect("probe folder");
        std::fs::set_permissions(probe.path(), std::fs::Permissions::from_mode(0o500))
            .expect("set the probe folder's mode");
        let blocked = std::fs::write(probe.path().join("probe"), "").is_err();
        std::fs::set_permissions(probe.path(), std::fs::Permissions::from_mode(0o700))
            .expect("restore the probe folder's mode");
        blocked
    }

    #[cfg(unix)]
    macro_rules! require_read_only_folder_blocks_writes {
        () => {
            if !read_only_folder_blocks_writes() {
                return;
            }
        };
    }

    /// Makes a folder writable again when dropped, so a test that fails
    /// whilst it is read-only leaves its temporary folder deletable.
    #[cfg(unix)]
    struct WritableAgain(PathBuf);

    #[cfg(unix)]
    impl WritableAgain {
        fn restore(&self) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700))
                .expect("make the auth folder writable again");
        }
    }

    #[cfg(unix)]
    impl Drop for WritableAgain {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    /// Answers the token request for `refresh` with `access` and
    /// `new_refresh`, first making `dir` read-only: the write check before the
    /// exchange passes and the store write after it fails. The guard makes
    /// `dir` writable again.
    #[cfg(unix)]
    async fn read_only_from_the_exchange(
        server: &wiremock::MockServer,
        dir: &Path,
        refresh: &str,
        access: &str,
        new_refresh: &str,
    ) -> WritableAgain {
        use std::os::unix::fs::PermissionsExt;
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, ResponseTemplate};

        let guard = WritableAgain(dir.to_path_buf());
        let dir = dir.to_path_buf();
        let minted = serde_json::json!({
            "access_token": access,
            "refresh_token": new_refresh,
            "token_type": "Bearer",
            "expires_in": 3600
        });
        Mock::given(method("POST"))
            .and(body_string_contains(format!("refresh_token={refresh}")))
            .respond_with(move |_: &wiremock::Request| {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))
                    .expect("make the auth folder read-only");
                ResponseTemplate::new(200).set_body_json(&minted)
            })
            .with_priority(1)
            .mount(server)
            .await;
        guard
    }

    async fn token_requests(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .map(|requests| requests.len())
            .unwrap_or(0)
    }

    fn user_context() -> ContextManager {
        let mut ctx = ContextManager::default_budget();
        ctx.add_message(Message::user("hello"));
        ctx
    }

    #[tokio::test]
    async fn unauthorized_stored_oauth_token_is_refreshed_once_and_retried() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let resp = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect("the retry with the refreshed token succeeds");

        assert_eq!(resp.message.content.as_deref(), Some("ok"));
        assert_eq!(provider.sent_keys(), ["old-access", "new-access"]);
        assert_eq!(token_requests(&server).await, 1);
        assert_eq!(
            stored_anthropic_token(&home),
            ("new-access".to_string(), "new-refresh".to_string())
        );

        // The provider keeps the new token for the next request.
        agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect("later requests send the refreshed token");
        assert_eq!(provider.sent_keys().last().map(String::as_str), Some("new-access"));
        assert_eq!(token_requests(&server).await, 1);
    }

    #[tokio::test]
    async fn unauthorized_stream_with_stored_oauth_token_is_refreshed_and_retried() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let out = agent
            .collect_stream_llm_response(
                &user_context(),
                &[],
                None,
                "anthropic:claude-test",
                None,
                &|_| {},
            )
            .await
            .expect("the stream retried with the refreshed token completes");

        let StreamCollectOutcome::Complete(resp) = out else {
            panic!("expected a complete stream");
        };
        assert_eq!(resp.message.content.as_deref(), Some("ok"));
        assert_eq!(provider.sent_keys(), ["old-access", "new-access"]);
        assert_eq!(token_requests(&server).await, 1);
        assert_eq!(stored_anthropic_token(&home).0, "new-access");
    }

    #[tokio::test]
    async fn native_anthropic_oauth_retry_replays_the_same_cached_prompt_body() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let (_home, token_server, cfg) = anthropic_oauth_fixture("old-access").await;
        let api = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&api)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "claude-test",
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn"
            })))
            .with_priority(2)
            .mount(&api)
            .await;
        let provider = Arc::new(
            crate::provider::AnthropicProvider::new("old-access")
                .with_oauth_store_credential(true)
                .with_model("claude-test")
                .with_base_url(api.uri()),
        );
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider);
        let mut ctx = ContextManager::default_budget();
        ctx.add_message(Message::system("Stable instructions."));
        ctx.add_message(Message::user("hello"));
        let response = agent
            .call_llm_with_retry(&ctx, &[], None, None)
            .await
            .expect("same prompt sent with the refreshed token");
        assert_eq!(response.message.content.as_deref(), Some("ok"));
        assert_eq!(token_requests(&token_server).await, 1);
        let requests = api
            .received_requests()
            .await
            .expect("two requests received");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, requests[1].body);
        let wire: serde_json::Value = serde_json::from_slice(&requests[0].body).expect("JSON body");
        assert_eq!(wire["system"][0]["cache_control"]["type"], "ephemeral");
    }

    #[tokio::test]
    async fn unauthorized_key_that_is_not_the_stored_token_is_not_refreshed() {
        let (home, server, cfg) = anthropic_oauth_fixture("stored-access").await;
        let provider = UnauthorizedUntilRefreshed::new("sk-ant-env-key", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let err = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect_err("a key from elsewhere keeps its 401");

        assert!(err.to_string().contains("401"), "{err}");
        assert_eq!(provider.sent_keys(), ["sk-ant-env-key"]);
        assert_eq!(token_requests(&server).await, 0);
        assert_eq!(stored_anthropic_token(&home).0, "stored-access");
    }

    #[tokio::test]
    async fn unauthorized_store_token_another_process_renewed_is_replaced_without_a_refresh() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "other-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        // The turn start reads the store the provider's token came from; then
        // another process renews it.
        agent.refresh_oauth_store_tokens_if_needed().await;
        store_anthropic_token(&home, "other-access", "other-refresh", "2099-01-01T00:00:00Z");

        let resp = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect("the replay sends the token the other process stored");

        assert_eq!(resp.message.content.as_deref(), Some("ok"));
        assert_eq!(provider.sent_keys(), ["old-access", "other-access"]);
        assert_eq!(token_requests(&server).await, 0);
        assert_eq!(
            stored_anthropic_token(&home),
            ("other-access".to_string(), "other-refresh".to_string())
        );
    }

    #[tokio::test]
    async fn unauthorized_store_token_renewed_to_an_expired_one_is_refreshed_from_it() {
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, ResponseTemplate};

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        Mock::given(method("POST"))
            .and(body_string_contains("refresh_token=other-refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "newer-access",
                "refresh_token": "newer-refresh",
                "token_type": "Bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "newer-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        agent.refresh_oauth_store_tokens_if_needed().await;
        // Another process stored a token that has expired since.
        store_anthropic_token(&home, "other-access", "other-refresh", "2000-01-01T00:00:00Z");

        let resp = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect("the replay sends a token refreshed from the stored one");

        assert_eq!(resp.message.content.as_deref(), Some("ok"));
        assert_eq!(provider.sent_keys(), ["old-access", "newer-access"]);
        assert_eq!(token_requests(&server).await, 1);
        assert_eq!(
            stored_anthropic_token(&home),
            ("newer-access".to_string(), "newer-refresh".to_string())
        );
    }

    #[tokio::test]
    async fn unauthorized_store_token_loaded_via_runtime_provider_adopts_after_many_rotations() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let seed_provider = UnauthorizedUntilRefreshed::new("unused", "unused");
        let agent = AgentLoop::new(cfg.clone(), Arc::new(ToolRegistry::new()), seed_provider);

        // Load through the real runtime provider path (`build_runtime_provider` ->
        // `resolve_oauth_store_api_key`), without calling `refresh_oauth_store_tokens_if_needed`.
        let built = agent
            .build_runtime_provider(
                "anthropic",
                "claude-test",
                Some("http://127.0.0.1:1"),
                None,
                None,
                None,
                None,
            )
            .expect("build runtime provider from tokens.json");
        assert_eq!(built.active_credential().as_deref(), Some("old-access"));

        // Rotate the store 6 times (> old 4-entry cap) whilst this process reads it.
        for n in 1..=6 {
            store_anthropic_token(
                &home,
                &format!("rot-access-{n}"),
                &format!("rot-refresh-{n}"),
                "2099-01-01T00:00:00Z",
            );
            assert_eq!(
                agent.resolve_oauth_store_api_key("anthropic").as_deref(),
                Some(format!("rot-access-{n}").as_str())
            );
        }

        let provider = UnauthorizedUntilRefreshed::new("old-access", "rot-access-6");
        let replay_agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        let resp = replay_agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect("old live token still adopts latest rotated token without refreshing");

        assert_eq!(resp.message.content.as_deref(), Some("ok"));
        assert_eq!(provider.sent_keys(), ["old-access", "rot-access-6"]);
        assert_eq!(token_requests(&server).await, 0);
    }

    #[tokio::test]
    async fn adopted_store_token_that_still_gets_unauthorized_is_refreshed_once() {
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, ResponseTemplate};

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        Mock::given(method("POST"))
            .and(body_string_contains("refresh_token=other-refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "fresh-access",
                "refresh_token": "fresh-refresh",
                "token_type": "Bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "fresh-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        assert_eq!(
            agent.resolve_oauth_store_api_key("anthropic").as_deref(),
            Some("old-access")
        );
        // Another process stored an unexpired token that the server rejects with 401.
        store_anthropic_token(
            &home,
            "revoked-access",
            "other-refresh",
            "2099-01-01T00:00:00Z",
        );

        let resp = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect("adopted token that 401s falls through to one refresh");

        assert_eq!(resp.message.content.as_deref(), Some("ok"));
        assert_eq!(
            provider.sent_keys(),
            ["old-access", "revoked-access", "fresh-access"]
        );
        assert_eq!(token_requests(&server).await, 1);
        assert_eq!(
            stored_anthropic_token(&home),
            ("fresh-access".to_string(), "fresh-refresh".to_string())
        );
    }

    #[tokio::test]
    async fn stream_adopted_store_token_that_still_gets_unauthorized_is_refreshed_once() {
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, ResponseTemplate};

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        Mock::given(method("POST"))
            .and(body_string_contains("refresh_token=other-refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "fresh-access",
                "refresh_token": "fresh-refresh",
                "token_type": "Bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "fresh-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        assert_eq!(
            agent.resolve_oauth_store_api_key("anthropic").as_deref(),
            Some("old-access")
        );
        store_anthropic_token(&home, "revoked-access", "other-refresh", "2099-01-01T00:00:00Z");

        let out = agent
            .collect_stream_llm_response(
                &user_context(),
                &[],
                None,
                "anthropic:claude-test",
                None,
                &|_| {},
            )
            .await
            .expect("streamed adopted token that 401s falls through to one refresh");

        assert!(matches!(
            out,
            StreamCollectOutcome::Complete(resp) if resp.message.content.as_deref() == Some("ok")
        ));
        assert_eq!(provider.sent_keys(), ["old-access", "revoked-access", "fresh-access"]);
        assert_eq!(token_requests(&server).await, 1);
    }

    #[tokio::test]
    async fn explicit_credential_matching_historical_store_token_is_not_overwritten_on_401() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let seed_provider = UnauthorizedUntilRefreshed::new("unused", "unused");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), seed_provider);
        // Record `old-access` as a historical store token, then rotate the store.
        assert_eq!(agent.resolve_oauth_store_api_key("anthropic").as_deref(), Some("old-access"));
        store_anthropic_token(&home, "other-account-access", "other-refresh", "2099-01-01T00:00:00Z");

        let explicit = agent
            .build_runtime_provider(
                "anthropic",
                "claude-test",
                Some("http://127.0.0.1:1"),
                None,
                Some("old-access"),
                None,
                None,
            )
            .expect("build provider with explicit key");
        assert!(!explicit.credential_from_oauth_store());
        assert!(!HangingProvider.credential_from_oauth_store());
        assert!(CodexProvider::new("k").with_oauth_store_credential(true).credential_from_oauth_store());

        let action = agent
            .oauth_refresher()
            .refresh_oauth_store_after_unauthorized("anthropic", explicit.as_ref(), Some("old-access"))
            .await;

        assert_eq!(action, OAuthUnauthorizedAction::None);
        assert_eq!(explicit.active_credential().as_deref(), Some("old-access"));
        assert_eq!(token_requests(&server).await, 0);
    }

    #[tokio::test]
    async fn hard_linked_store_stops_refresh_before_token_exchange() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let store = home.path().join("auth").join("tokens.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o644))
                .expect("expose store for hard-link guard");
        }
        std::fs::hard_link(&store, home.path().join("auth").join("tokens-alias.json"))
            .expect("create hard link to token store");
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let err = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect_err("hard-linked store refuses refresh before spending refresh token");

        assert!(err.to_string().contains("401"), "{err}");
        assert_eq!(provider.sent_keys(), ["old-access"]);
        assert_eq!(token_requests(&server).await, 0);
        assert_eq!(stored_anthropic_token(&home).0, "old-access");
    }

    #[tokio::test]
    async fn runtime_api_key_source_covers_copilot_env_override_and_codex_oauth_store() {
        let (home, _server, cfg) = anthropic_oauth_fixture("old-access").await;
        let _env_lock = env_test_lock();
        std::fs::write(
            home.path().join("auth").join("tokens.json"),
            serde_json::json!({
                "openai-codex": {
                    "provider": "openai-codex",
                    "access_token": "codex-oauth-access",
                    "refresh_token": "codex-refresh",
                    "token_type": "Bearer",
                    "expires_at": "2099-01-01T00:00:00Z"
                }
            })
            .to_string(),
        )
        .expect("write codex token store");
        let agent = AgentLoop::new(
            cfg,
            Arc::new(ToolRegistry::new()),
            UnauthorizedUntilRefreshed::new("unused", "unused"),
        );

        assert_eq!(
            agent.resolve_runtime_api_key("copilot-acp", None, None).as_deref(),
            Some("copilot-acp")
        );
        assert!(agent.resolve_runtime_api_key("anthropic", Some("PATH"), None).is_some());
        let codex = agent
            .build_runtime_provider(
                "openai-codex",
                "gpt-5.3-codex",
                Some("http://127.0.0.1:1"),
                None,
                None,
                None,
                None,
            )
            .expect("build codex runtime provider from tokens.json");
        assert!(codex.credential_from_oauth_store());
        assert_eq!(codex.active_credential().as_deref(), Some("codex-oauth-access"));
    }

    #[tokio::test]
    async fn hydrated_oauth_env_credential_retains_store_provenance_and_refreshes_on_401() {
        const HYDRATED_VAR: &str = "HERMES_TEST_HYDRATED_OAUTH_ENV_TOKEN";
        const EXTERNAL_VAR: &str = "HERMES_TEST_EXTERNAL_OAUTH_ENV_TOKEN";
        struct ClearEnv(&'static str);
        impl Drop for ClearEnv {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        let (_home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let _g1 = ClearEnv(HYDRATED_VAR);
        let _g2 = ClearEnv(EXTERNAL_VAR);
        std::env::set_var(HYDRATED_VAR, "old-access");
        std::env::set_var(EXTERNAL_VAR, "old-access");
        crate::provider_profiles::record_hydrated_oauth_env_token(HYDRATED_VAR, "old-access");

        let mut hydrated_cfg = cfg.clone();
        hydrated_cfg
            .runtime_providers
            .entry("anthropic".to_string())
            .or_default()
            .api_key_env = Some(HYDRATED_VAR.to_string());
        let hydrated_agent = AgentLoop::new(
            hydrated_cfg,
            Arc::new(ToolRegistry::new()),
            UnauthorizedUntilRefreshed::new("unused", "unused"),
        );
        let hydrated = hydrated_agent
            .build_runtime_provider("anthropic", "claude-test", Some("http://127.0.0.1:1"), None, None, None, None)
            .expect("build provider from hydrated env var");
        assert!(hydrated.credential_from_oauth_store());
        let action = hydrated_agent
            .oauth_refresher()
            .refresh_oauth_store_after_unauthorized("anthropic", hydrated.as_ref(), Some("old-access"))
            .await;
        assert_eq!(action, OAuthUnauthorizedAction::Refreshed);
        assert_eq!(hydrated.active_credential().as_deref(), Some("new-access"));
        assert_eq!(token_requests(&server).await, 1);

        // An independently set env var holding the same token keeps `from_oauth_store = false`.
        let external = hydrated_agent
            .build_runtime_provider("anthropic", "claude-test", Some("http://127.0.0.1:1"), Some(EXTERNAL_VAR), None, None, None)
            .expect("build provider from external env var");
        assert!(!external.credential_from_oauth_store());
        crate::provider_profiles::record_hydrated_oauth_env_token(HYDRATED_VAR, "   ");
        assert!(!crate::provider_profiles::is_hydrated_oauth_env_token(HYDRATED_VAR, "   "));
        assert!(!crate::provider_profiles::is_hydrated_oauth_env_token(HYDRATED_VAR, "old-access"));
        assert_eq!(
            crate::provider_profiles::provider_api_key_from_env("bedrock").as_deref(),
            Some(BEDROCK_AUTH_MARKER)
        );
    }

    #[tokio::test]
    async fn hydrated_env_token_adopts_concurrent_rotation_via_configured_env_ref() {
        const HYDRATED_VAR: &str = "HERMES_TEST_CONCURRENT_HYDRATED_KEY";
        struct ClearEnv(&'static str);
        impl Drop for ClearEnv {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        let (home, server, mut cfg) = anthropic_oauth_fixture("old-access").await;
        let store = home.path().join("auth").join("tokens.json");
        let _guard = ClearEnv(HYDRATED_VAR);
        std::env::set_var(HYDRATED_VAR, "old-access");
        crate::provider_profiles::record_hydrated_oauth_env_token_for_store(
            HYDRATED_VAR,
            &store,
            "anthropic",
            "old-access",
        );

        // Another process rotates the store BEFORE the agent ever reads `tokens.json`.
        store_anthropic_token(&home, "rotated-access", "rotated-refresh", "2099-01-01T00:00:00Z");

        cfg.runtime_providers
            .entry("anthropic".to_string())
            .or_default()
            .api_key = Some(format!("${{{HYDRATED_VAR}}}"));
        let agent = AgentLoop::new(
            cfg,
            Arc::new(ToolRegistry::new()),
            UnauthorizedUntilRefreshed::new("unused", "unused"),
        );
        let built = agent
            .build_runtime_provider("anthropic", "claude-test", Some("http://127.0.0.1:1"), None, None, None, None)
            .expect("build provider from configured ${ENV_VAR}");
        assert!(built.credential_from_oauth_store());
        let action = agent
            .oauth_refresher()
            .refresh_oauth_store_after_unauthorized("anthropic", built.as_ref(), Some("old-access"))
            .await;
        assert_eq!(action, OAuthUnauthorizedAction::Adopted);
        assert_eq!(built.active_credential().as_deref(), Some("rotated-access"));
        assert_eq!(token_requests(&server).await, 0);
    }

    #[test]
    fn configured_external_env_ref_and_literal_api_key_keep_false_provenance() {
        const EXTERNAL_VAR: &str = "HERMES_TEST_CONCURRENT_EXTERNAL_KEY";
        fn no_oauth(_: &str) -> Option<String> {
            None
        }
        assert!(no_oauth("anthropic").is_none());
        std::env::set_var(EXTERNAL_VAR, "old-access");
        let ext_ref = crate::provider_profiles::resolve_provider_api_key_with_source(
            &["anthropic"],
            Some(&format!("${{{EXTERNAL_VAR}}}")),
            None,
            no_oauth,
        );
        let lit = crate::provider_profiles::resolve_provider_api_key_with_source(
            &["anthropic"],
            Some("sk-ant-literal"),
            None,
            no_oauth,
        );
        let unwrapped = crate::provider_profiles::resolve_provider_api_key(
            &["anthropic"],
            Some("sk-ant-literal"),
            None,
            no_oauth,
        );
        std::env::remove_var(EXTERNAL_VAR);
        assert_eq!(ext_ref, Some(("old-access".to_string(), false)));
        assert_eq!(lit, Some(("sk-ant-literal".to_string(), false)));
        assert_eq!(unwrapped.as_deref(), Some("sk-ant-literal"));
    }

    #[tokio::test]
    async fn yaml_expanded_env_ref_and_env_bridge_preserve_oauth_provenance_and_adopt() {
        const PROVIDER_VAR: &str = "HERMES_TEST_YAML_ROUTE_PROVIDER";
        const YAML_VAR: &str = "HERMES_TEST_YAML_EXPANDED_ANTHROPIC_KEY";
        const CODEX_VAR: &str = "HERMES_OPENAI_CODEX_API_KEY";
        struct ClearEnv(&'static str);
        impl Drop for ClearEnv {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        let (home, server, mut cfg) = anthropic_oauth_fixture("old-access").await;
        let store = home.path().join("auth").join("tokens.json");
        let (agent, built_anth, built_codex) = {
            let _env_lock = env_test_lock();
            let (_g0, _g1, _g2) = (ClearEnv(PROVIDER_VAR), ClearEnv(YAML_VAR), ClearEnv(CODEX_VAR));
            std::env::set_var(PROVIDER_VAR, "anthropic");
            std::env::set_var(YAML_VAR, "old-access");
            std::env::set_var(CODEX_VAR, "codex-old-access");
            crate::provider_profiles::record_hydrated_oauth_env_token_for_store(YAML_VAR, &store, "anthropic", "old-access");
            crate::provider_profiles::record_hydrated_oauth_env_token_for_store(CODEX_VAR, &store, "openai-codex", "codex-old-access");

            let yaml_path = home.path().join("config.yaml");
            std::fs::write(&yaml_path, format!("model:\n  provider: \"${{{PROVIDER_VAR}}}\"\n  default: claude-test\n  api_key: \"${{{YAML_VAR}}}\"\n")).expect("write config.yaml");
            let loaded = hermes_config::load_config(home.path().to_str()).expect("load config");
            let (anth, codex) = (&loaded.llm_providers["anthropic"], &loaded.llm_providers["openai-codex"]);
            assert_eq!((anth.api_key.as_deref(), anth.api_key_env_source.as_deref()), (Some("old-access"), Some(YAML_VAR)));
            assert_eq!(codex.api_key_env_source.as_deref(), Some(CODEX_VAR));

            std::fs::write(&store, serde_json::json!({
                "anthropic": { "provider": "anthropic", "access_token": "rotated-yaml-access", "refresh_token": "rot-ref", "expires_at": "2099-01-01T00:00:00Z" },
                "openai-codex": { "provider": "openai-codex", "access_token": "codex-rotated-access", "refresh_token": "codex-rot", "expires_at": "2099-01-01T00:00:00Z" }
            }).to_string()).expect("rotate both store entries");
            for (name, p) in [("anthropic", anth), ("openai-codex", codex)] {
                let entry = cfg.runtime_providers.entry(name.to_string()).or_default();
                entry.api_key = p.api_key.clone();
                entry.api_key_env_source = p.api_key_env_source.clone();
            }
            let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), UnauthorizedUntilRefreshed::new("unused", "unused"));
            let built_anth = agent.build_runtime_provider("anthropic", "claude-test", Some("http://127.0.0.1:1"), None, None, None, None).expect("build anthropic");
            let built_codex = agent.build_runtime_provider("openai-codex", "gpt-5.3-codex", Some("http://127.0.0.1:1"), None, None, None, None).expect("build codex");
            assert!(built_anth.credential_from_oauth_store() && built_codex.credential_from_oauth_store());
            (agent, built_anth, built_codex)
        };
        let a_act = agent.oauth_refresher().refresh_oauth_store_after_unauthorized("anthropic", built_anth.as_ref(), Some("old-access")).await;
        let c_act = agent.oauth_refresher().refresh_oauth_store_after_unauthorized("openai-codex", built_codex.as_ref(), Some("codex-old-access")).await;
        assert_eq!((a_act, c_act), (OAuthUnauthorizedAction::Adopted, OAuthUnauthorizedAction::Adopted));
        assert_eq!(built_anth.active_credential().as_deref(), Some("rotated-yaml-access"));
        assert_eq!(built_codex.active_credential().as_deref(), Some("codex-rotated-access"));
        assert_eq!(token_requests(&server).await, 0);
    }

    #[test]
    fn oauth_unauthorized_retry_bounds_adoption_and_refresh() {
        let mut retry = OAuthUnauthorizedRetry::default();
        assert!(retry.can_attempt());
        assert!(!retry.record(OAuthUnauthorizedAction::None));
        assert!(retry.record(OAuthUnauthorizedAction::Adopted));
        assert!(!retry.record(OAuthUnauthorizedAction::Adopted));
        assert!(retry.can_attempt());
        assert!(retry.record(OAuthUnauthorizedAction::Refreshed));
        assert!(!retry.can_attempt());
    }

    #[tokio::test]
    async fn unauthorized_refresh_returns_none_on_invalid_inputs_and_unreplaceable_provider() {
        let (home, _server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        let oauth = agent.oauth_refresher();
        let none = OAuthUnauthorizedAction::None;
        let check = |name, sent| oauth.refresh_oauth_store_after_unauthorized(name, provider.as_ref(), sent);

        assert_eq!(check("anthropic", Some("  ")).await, none);
        assert_eq!(check("unknown-provider", Some("old-access")).await, none);
        assert_eq!(
            OAuthRefresher::apply_unauthorized_credential(
                &HangingProvider,
                "new-access",
                OAuthUnauthorizedAction::Refreshed,
            ),
            none
        );

        // Blank access token or missing provider entry both return None.
        store_anthropic_token(&home, "   ", "old-refresh", "2099-01-01T00:00:00Z");
        assert_eq!(check("anthropic", Some("old-access")).await, none);
        std::fs::write(home.path().join("auth").join("tokens.json"), "{}").expect("clear store");
        assert_eq!(check("anthropic", Some("old-access")).await, none);
    }

    #[test]
    fn store_issued_tokens_remember_tokens_across_rotations_per_provider() {
        let home = tempfile::tempdir().expect("store folder");
        let path = home.path().join("tokens.json");
        let read = |access: &str| {
            let store = serde_json::json!({"anthropic": {"access_token": access}});
            AgentLoop::oauth_store_entries(&path, &store.to_string()).expect("store entries");
        };
        let issued = |access: &str| AgentLoop::store_issued_oauth_token(&path, "anthropic", access);

        for n in 0..=8 {
            read(&format!("rotated-access-{n}"));
        }
        // Reading the current token again or an empty token drops nothing.
        read("rotated-access-8");
        AgentLoop::record_store_issued_oauth_token(&path, "anthropic", "   ");

        for n in 0..=8 {
            assert!(issued(&format!("rotated-access-{n}")), "token {n} is kept");
        }
        assert!(!issued("   "));
        assert!(!AgentLoop::store_issued_oauth_token(
            &path,
            "openai",
            "rotated-access-1"
        ));
    }

    #[tokio::test]
    async fn unauthorized_after_refresh_ends_the_call_without_a_second_refresh() {
        let (_home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "never-accepted");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let err = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect_err("the refreshed token is refused too");

        assert!(err.to_string().contains("401"), "{err}");
        assert_eq!(provider.sent_keys(), ["old-access", "new-access"]);
        assert_eq!(token_requests(&server).await, 1);
    }

    #[tokio::test]
    async fn forbidden_that_mentions_unauthorized_is_not_refreshed() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::refusing(
            "old-access",
            "new-access",
            "API error 403 Forbidden: unauthorized",
        );
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let err = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect_err("a 403 keeps its refusal");
        assert!(err.to_string().contains("403"), "{err}");
        let out = agent
            .collect_stream_llm_response(&user_context(), &[], None, "anthropic:claude-test", None, &|_| {})
            .await;
        match out {
            Err(e) => assert!(e.to_string().contains("403"), "{e}"),
            Ok(_) => panic!("the stream should fail"),
        }

        assert_eq!(provider.sent_keys(), ["old-access", "old-access"]);
        assert_eq!(token_requests(&server).await, 0);
        assert_eq!(stored_anthropic_token(&home).0, "old-access");
    }

    #[tokio::test]
    async fn unauthorized_stream_after_refresh_ends_without_a_second_refresh() {
        let (_home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "never-accepted");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let out = agent
            .collect_stream_llm_response(&user_context(), &[], None, "anthropic:claude-test", None, &|_| {})
            .await;

        match out {
            Err(e) => assert!(e.to_string().contains("401"), "{e}"),
            Ok(_) => panic!("the stream should fail"),
        }
        assert_eq!(provider.sent_keys(), ["old-access", "new-access"]);
        assert_eq!(token_requests(&server).await, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_refresh_is_shared_across_homes_that_use_one_store() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        require_read_only_folder_blocks_writes!();

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let auth_dir = home.path().join("auth");
        let alias_home = tempfile::tempdir().expect("second Hermes home");
        let alias_auth = alias_home.path().join("auth");
        std::fs::create_dir(&alias_auth).expect("second auth directory");
        symlink(auth_dir.join("tokens.json"), alias_auth.join("tokens.json"))
            .expect("both homes use the same store");
        let mut alias_cfg = cfg.clone();
        alias_cfg.hermes_home = Some(alias_home.path().to_string_lossy().into_owned());
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(alias_cfg, Arc::new(ToolRegistry::new()), provider.clone());
        let second_agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider);

        // Once the token request is in, neither a write in place nor a new
        // file beside it can succeed.
        let store = auth_dir.join("tokens.json");
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o400))
            .expect("make the store read-only");
        let writable =
            read_only_from_the_exchange(&server, &auth_dir, "old-refresh", "new-access", "new-refresh")
                .await;
        let result = agent.call_llm_with_retry(&user_context(), &[], None, None).await;
        writable.restore();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o600))
            .expect("make the store writable again");

        result.expect("the refreshed token is used although it was not stored");
        assert_eq!(stored_anthropic_token(&home).0, "old-access");

        // The other home sees and stores the kept credential without another exchange.
        assert_eq!(
            second_agent.resolve_oauth_store_api_key("anthropic").as_deref(),
            Some("new-access")
        );
        second_agent.refresh_oauth_store_tokens_if_needed().await;
        assert_eq!(
            stored_anthropic_token(&home),
            ("new-access".to_string(), "new-refresh".to_string())
        );
        assert_eq!(token_requests(&server).await, 1);
    }

    /// Refreshes after a 401 whilst the store cannot be written, has another
    /// process write `later`, then runs the next turn's store step.
    #[cfg(unix)]
    async fn kept_token_meets_a_writer(later: serde_json::Value) -> tempfile::TempDir {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let auth_dir = home.path().join("auth");
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let writable =
            read_only_from_the_exchange(&server, &auth_dir, "old-refresh", "new-access", "new-refresh")
                .await;
        let result = agent.call_llm_with_retry(&user_context(), &[], None, None).await;
        std::fs::write(auth_dir.join("tokens.json"), later.to_string()).expect("other writer");
        writable.restore();
        result.expect("the refreshed token is used although it was not stored");

        agent.refresh_oauth_store_tokens_if_needed().await;
        home
    }

    #[cfg(unix)]
    async fn kept_token_gives_way_to_a_writer(access: &str, refresh: &str) {
        require_read_only_folder_blocks_writes!();
        let home = kept_token_meets_a_writer(serde_json::json!({
            "anthropic": {
                "provider": "anthropic",
                "access_token": access,
                "refresh_token": refresh,
                "expires_at": "2199-01-01T00:00:00Z"
            }
        }))
        .await;
        assert_eq!(
            stored_anthropic_token(&home),
            (access.to_string(), refresh.to_string())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kept_token_gives_way_to_one_another_writer_stored() {
        kept_token_gives_way_to_a_writer("other-access", "other-refresh").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kept_token_gives_way_to_a_writer_that_rotated_only_the_refresh_token() {
        kept_token_gives_way_to_a_writer("new-access", "writer-refresh").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kept_token_is_not_written_back_after_another_writer_removed_its_entry() {
        require_read_only_folder_blocks_writes!();
        let home = kept_token_meets_a_writer(serde_json::json!({})).await;
        let raw = std::fs::read_to_string(home.path().join("auth").join("tokens.json"))
            .expect("read token store");
        let store: serde_json::Value = serde_json::from_str(&raw).expect("token store json");
        assert!(store.get("anthropic").is_none(), "{store}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn second_exchange_that_cannot_be_stored_is_kept_too() {
        require_read_only_folder_blocks_writes!();
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let auth_dir = home.path().join("auth");
        let writable =
            read_only_from_the_exchange(&server, &auth_dir, "old-refresh", "new-access", "new-refresh")
                .await;
        let _also_writable = read_only_from_the_exchange(
            &server,
            &auth_dir,
            "new-refresh",
            "newer-access",
            "newer-refresh",
        )
        .await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "never-accepted");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        // Each call refreshes once: old to new, then new to newer. Each
        // exchange leaves the folder read-only, so neither result is written.
        let first = agent.call_llm_with_retry(&user_context(), &[], None, None).await;
        writable.restore();
        let second = agent.call_llm_with_retry(&user_context(), &[], None, None).await;
        writable.restore();
        assert!(first.is_err() && second.is_err());
        assert_eq!(
            provider.sent_keys(),
            ["old-access", "new-access", "new-access", "newer-access"]
        );
        assert_eq!(token_requests(&server).await, 2);

        agent.refresh_oauth_store_tokens_if_needed().await;
        assert_eq!(
            stored_anthropic_token(&home),
            ("newer-access".to_string(), "newer-refresh".to_string())
        );
    }

    #[tokio::test]
    async fn concurrent_unauthorized_calls_exchange_the_refresh_token_once() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let first = AgentLoop::new(cfg.clone(), Arc::new(ToolRegistry::new()), provider.clone());
        let second = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        let (ctx_a, ctx_b) = (user_context(), user_context());

        let (a, b) = tokio::join!(
            first.call_llm_with_retry(&ctx_a, &[], None, None),
            second.call_llm_with_retry(&ctx_b, &[], None, None)
        );

        a.expect("the first call succeeds after the refresh");
        b.expect("the second call succeeds with the token the first one got");
        assert_eq!(token_requests(&server).await, 1);
        assert_eq!(stored_anthropic_token(&home).0, "new-access");
    }

    /// Refreshes after a 401 whilst `holder` holds the store lock for 300 ms,
    /// and checks that no token request goes out until it is released.
    async fn refresh_waits_for(
        holder: std::fs::File,
        server: &wiremock::MockServer,
        cfg: AgentConfig,
    ) {
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let before = token_requests(server).await;
            holder.unlock().expect("release the store lock");
            before
        };
        let ctx = user_context();
        let (result, exchanged_while_held) =
            tokio::join!(agent.call_llm_with_retry(&ctx, &[], None, None), release);

        assert_eq!(exchanged_while_held, 0);
        result.expect("the refresh goes ahead once the lock is released");
        assert_eq!(token_requests(server).await, 1);
    }

    #[tokio::test]
    async fn refresh_waits_while_another_process_holds_the_store_lock() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        // Another process's handle on the lock file beside the store.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(home.path().join("auth").join("tokens.json.lock"))
            .expect("lock file");
        holder.lock().expect("hold the store lock");
        refresh_waits_for(holder, &server, cfg).await;
    }

    #[tokio::test]
    async fn refresh_waits_for_a_lock_taken_through_hermes_auth() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let store = std::fs::canonicalize(home.path().join("auth").join("tokens.json"))
            .expect("resolved store");
        let holder = hermes_auth::lock_resolved_store(&store)
            .await
            .expect("hold the store lock");
        refresh_waits_for(holder, &server, cfg).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn store_folder_that_cannot_be_written_stops_the_exchange_and_backs_off() {
        use std::os::unix::fs::PermissionsExt;
        require_read_only_folder_blocks_writes!();

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let auth_dir = home.path().join("auth");
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        let writable = WritableAgain(auth_dir.clone());

        std::fs::set_permissions(&auth_dir, std::fs::Permissions::from_mode(0o500))
            .expect("make the auth folder read-only");
        let refused = agent.call_llm_with_retry(&user_context(), &[], None, None).await;
        writable.restore();
        let err = refused.expect_err("the 401 stands without room to store a new token");
        assert!(err.to_string().contains("401"), "{err}");
        assert_eq!(token_requests(&server).await, 0);

        // The failed check backs off the next refresh, as a failed exchange does.
        agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect_err("the back-off holds");
        assert_eq!(provider.sent_keys(), ["old-access", "old-access"]);
        assert_eq!(token_requests(&server).await, 0);
        assert_eq!(
            stored_anthropic_token(&home),
            ("old-access".to_string(), "old-refresh".to_string())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn linked_store_uses_the_target_lock_and_keeps_the_link() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let auth = home.path().join("auth");
        let link = auth.join("tokens.json");
        let target = auth.join("shared-store");
        std::fs::rename(&link, &target).expect("move the fixture store");
        std::os::unix::fs::symlink("shared-store", &link).expect("link the fixture store");
        std::fs::remove_file(auth.join("tokens.json.lock")).expect("remove the original lock");

        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider);
        agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect("the linked store refreshes normally");

        assert_eq!(token_requests(&server).await, 1);
        assert_eq!(stored_anthropic_token(&home).0, "new-access");
        assert_eq!(std::fs::read_link(&link).expect("keep the original link"), Path::new("shared-store"));
        assert!(auth.join("shared-store.lock").is_file());
        assert!(!auth.join("tokens.json.lock").exists());
    }

    #[tokio::test]
    async fn store_lock_that_cannot_be_taken_stops_the_refresh() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let lock_path = home.path().join("auth").join("tokens.json.lock");
        std::fs::remove_file(&lock_path).expect("remove the lock file");
        std::fs::create_dir(&lock_path).expect("a folder where the lock file belongs");
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let err = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect_err("the 401 stands without the store lock");

        assert!(err.to_string().contains("401"), "{err}");
        assert_eq!(provider.sent_keys(), ["old-access"]);
        assert_eq!(token_requests(&server).await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn token_endpoint_that_never_answers_ends_the_refresh() {
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(3600)))
            .with_priority(1)
            .mount(&server)
            .await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "new-access");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let err = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect_err("the 401 stands when the refresh times out");

        assert!(err.to_string().contains("401"), "{err}");
        assert_eq!(provider.sent_keys(), ["old-access"]);
        assert_eq!(stored_anthropic_token(&home).0, "old-access");
    }

    #[tokio::test]
    async fn bad_request_whose_text_contains_401_is_not_refreshed() {
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = UnauthorizedUntilRefreshed::refusing(
            "old-access",
            "new-access",
            "API error 400 Bad Request: prompt is too long: 240100 tokens > 200000 maximum",
        );
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let err = agent
            .call_llm_with_retry(&user_context(), &[], None, None)
            .await
            .expect_err("a 400 keeps its refusal");

        assert!(err.to_string().contains("400"), "{err}");
        assert_eq!(provider.sent_keys(), ["old-access"]);
        assert_eq!(token_requests(&server).await, 0);
        assert_eq!(stored_anthropic_token(&home).0, "old-access");
    }

    #[tokio::test]
    async fn unauthorized_stream_after_delivered_output_is_not_replayed() {
        let thinking = StreamChunk {
            delta: Some(hermes_core::StreamDelta {
                content: None,
                tool_calls: None,
                extra: Some(serde_json::json!({ "thinking": "planning" })),
            }),
            finish_reason: None,
            usage: None,
        };
        let (_home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider =
            UnauthorizedUntilRefreshed::streaming_before_refusal("old-access", "new-access", thinking);
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());

        let out = agent
            .collect_stream_llm_response(&user_context(), &[], None, "anthropic:claude-test", None, &|_| {})
            .await;

        match out {
            Err(e) => assert!(e.to_string().contains("401"), "{e}"),
            Ok(_) => panic!("the stream should fail"),
        }
        assert_eq!(provider.sent_keys(), ["old-access"]);
        assert_eq!(token_requests(&server).await, 0);
    }

    #[tokio::test]
    async fn routed_provider_replays_with_the_refreshed_token_not_its_configured_key() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, ResponseTemplate};

        let (home, server, mut cfg) = anthropic_oauth_fixture("old-access").await;
        // The route's configured key came from a vault-hydrated env var holding
        // the stored token, so a rebuilt route would send it again.
        const HYDRATED_VAR: &str = "HERMES_TEST_ROUTED_REPLAY_OAUTH_KEY";
        crate::provider_profiles::record_hydrated_oauth_env_token(HYDRATED_VAR, "old-access");
        if let Some(anthropic) = cfg.runtime_providers.get_mut("anthropic") {
            anthropic.api_key = Some("old-access".to_string());
            anthropic.api_key_env_source = Some(HYDRATED_VAR.to_string());
        }
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "new-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(401).set_body_string("invalid x-api-key"))
            .with_priority(2)
            .mount(&server)
            .await;
        let primary = UnauthorizedUntilRefreshed::new("primary-key", "primary-key");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), primary.clone());
        let mut route = agent.turn_route_cost_guard("claude-test".to_string());
        route.provider = Some("anthropic".to_string());
        route.base_url = Some(server.uri());

        let resp = agent
            .call_llm_with_retry(&user_context(), &[], Some(&route), None)
            .await
            .expect("the replay sends the refreshed token");

        assert_eq!(resp.message.content.as_deref(), Some("ok"));
        let sent: Vec<String> = server
            .received_requests()
            .await
            .expect("recorded requests")
            .iter()
            .filter(|r| r.url.path() == "/v1/messages")
            .filter_map(|r| r.headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(str::to_string))
            .collect();
        assert_eq!(sent, ["old-access", "new-access"]);
        assert_eq!(stored_anthropic_token(&home).0, "new-access");
        assert!(primary.sent_keys().is_empty());
    }

    /// A token request still in flight when its test ends, as in
    /// `token_endpoint_that_never_answers_ends_the_refresh`, must not be
    /// counted by a later test, so a finished fixture's token endpoint closes
    /// rather than going back to a pool other tests draw from.
    #[tokio::test]
    async fn finished_fixture_token_endpoint_stops_listening() {
        let (_home, server, _cfg) = anthropic_oauth_fixture("old-access").await;
        let address = *server.address();
        drop(server);
        for _ in 0..100 {
            if std::net::TcpStream::connect(address).is_err() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the token endpoint at {address} still accepts connections after its test ended");
    }

    // Fixture tokens are built at run time, so no source line looks like a
    // credential to a secret scanner.
    #[tokio::test]
    async fn token_store_tokens_are_registered_for_masking() {
        let tmp = tempfile::tempdir().expect("token store folder");
        let path = tmp.path().join("tokens.json");
        let access = format!("agent-store-access-{}", "1".repeat(12));
        let refresh = format!("agent-store-refresh-{}", "2".repeat(12));
        let store = serde_json::json!({"anthropic": {
            "access_token": access,
            "refresh_token": refresh
        }});
        std::fs::write(&path, store.to_string()).expect("token store");

        assert!(AgentLoop::read_oauth_store(&path).await.is_some());

        for token in [&access, &refresh] {
            assert!(
                hermes_core::secret_values::find(token).is_some(),
                "{token} is not masked"
            );
        }
    }

    /// Exchanges a stored Anthropic credential whose tokens end in `tag`,
    /// with the auth folder writable or not, and returns the minted access
    /// and refresh tokens. Nothing reads the store after the exchange.
    async fn refresh_with_store_writable(tag: &str, writable: bool) -> (String, String) {
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, ResponseTemplate};

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let auth_dir = home.path().join("auth");
        let stored_refresh = format!("refreshed-store-old-{tag}-{}", "4".repeat(12));
        let access = format!("refreshed-store-access-{tag}-{}", "5".repeat(12));
        let refresh = format!("refreshed-store-refresh-{tag}-{}", "6".repeat(12));
        let store = serde_json::json!({"anthropic": {
            "provider": "anthropic",
            "access_token": "old-access",
            "refresh_token": stored_refresh,
            "expires_at": "2000-01-01T00:00:00Z"
        }});
        std::fs::write(auth_dir.join("tokens.json"), store.to_string()).expect("token store");
        Mock::given(method("POST"))
            .and(body_string_contains(format!("refresh_token={stored_refresh}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": access,
                "refresh_token": refresh,
                "token_type": "Bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        let provider = UnauthorizedUntilRefreshed::new("old-access", "unused");
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider);
        let oauth = agent.oauth_refresher();
        let locked = oauth.lock_oauth_store().await.expect("store lock");
        let entries = AgentLoop::read_oauth_store(&locked.path)
            .await
            .expect("stored credential");

        assert!(writable || cfg!(unix), "only a Unix folder mode refuses the write");
        #[cfg(unix)]
        let read_only = if writable {
            None
        } else {
            Some(
                read_only_from_the_exchange(&server, &auth_dir, &stored_refresh, &access, &refresh)
                    .await,
            )
        };
        let minted = oauth
            .refresh_oauth_store_entry(&locked, "anthropic", &entries["anthropic"])
            .await;
        #[cfg(unix)]
        if let Some(read_only) = read_only {
            read_only.restore();
            assert_eq!(stored_anthropic_token(&home).1, stored_refresh, "the write failed");
        }
        assert_eq!(minted.as_deref(), Some(access.as_str()));
        (access, refresh)
    }

    fn assert_masked(tokens: [String; 2]) {
        for token in tokens {
            assert!(
                hermes_core::secret_values::find(&token).is_some(),
                "{token} is not masked"
            );
        }
    }

    #[tokio::test]
    async fn a_refreshed_token_is_registered_before_the_store_is_read_again() {
        let (access, refresh) = refresh_with_store_writable("written", true).await;
        assert_masked([access, refresh]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refreshed_token_that_cannot_be_written_is_registered() {
        // Running as root, a folder's mode does not stop the write, so the
        // store is left writable and only the registration is checked.
        let (access, refresh) =
            refresh_with_store_writable("unwritten", !read_only_folder_blocks_writes()).await;
        assert_masked([access, refresh]);
    }
