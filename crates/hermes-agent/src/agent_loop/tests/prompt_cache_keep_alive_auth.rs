    // Keep-alives whose credential lapsed whilst the session idled. They use
    // real time: the token exchange is network I/O, which paused time would
    // skip past to its timeout.

    /// Holds a cached prefix for the `accepted` key and answers 401 to any
    /// other, sending the key it holds as `replace_credential` leaves it.
    struct KeyedCacheProvider {
        key: Mutex<String>,
        accepted: &'static str,
        /// Another caller's renewal, landing whilst the first request is out.
        renewed_meanwhile: Mutex<Option<&'static str>>,
        sent_keys: Mutex<Vec<String>>,
    }

    impl KeyedCacheProvider {
        fn new(key: &str, accepted: &'static str) -> Arc<Self> {
            Arc::new(Self {
                key: Mutex::new(key.to_string()),
                accepted,
                renewed_meanwhile: Mutex::new(None),
                sent_keys: Mutex::new(Vec::new()),
            })
        }

        fn sent_keys(&self) -> Vec<String> {
            self.sent_keys.lock().expect("sent lock").clone()
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for KeyedCacheProvider {
        async fn chat_completion(
            &self,
            _: &[Message],
            _: &[ToolSchema],
            _: Option<u32>,
            _: Option<f64>,
            _: Option<&str>,
            _: Option<&serde_json::Value>,
        ) -> Result<LlmResponse, AgentError> {
            let key = self.key.lock().expect("key lock").clone();
            self.sent_keys.lock().expect("sent lock").push(key.clone());
            if let Some(renewed) = self.renewed_meanwhile.lock().expect("renewal lock").take() {
                *self.key.lock().expect("key lock") = renewed.to_string();
            }
            if key != self.accepted {
                return Err(AgentError::LlmApi(
                    "API error 401 Unauthorized: invalid x-api-key".to_string(),
                ));
            }
            Ok(LlmResponse {
                message: Message::assistant("."),
                usage: Some(hermes_core::UsageStats {
                    prompt_tokens: 40_010,
                    completion_tokens: 1,
                    total_tokens: 40_011,
                    estimated_cost: None,
                    cache_read_tokens: 40_000,
                    cache_write_tokens: 0,
                }),
                model: "claude-test".to_string(),
                finish_reason: Some("max_tokens".to_string()),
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
            futures::stream::empty().boxed()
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

    /// The last request of a turn on `provider`, renewed through the store
    /// and token endpoint `cfg` names.
    fn keep_alive_request(
        provider: Arc<KeyedCacheProvider>,
        cfg: AgentConfig,
    ) -> crate::context::cache_keep_alive::CachedRequest {
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), provider.clone());
        crate::context::cache_keep_alive::CachedRequest {
            provider,
            messages: vec![Message::system("stable"), Message::user("hello")],
            tools: Vec::new(),
            model: "claude-test".to_string(),
            extra_body: None,
            usage: hermes_core::UsageStats {
                prompt_tokens: 40_010,
                completion_tokens: 1,
                total_tokens: 40_011,
                estimated_cost: None,
                cache_read_tokens: 40_000,
                cache_write_tokens: 0,
            },
            sent_at: tokio::time::Instant::now(),
            provider_name: "anthropic".to_string(),
            oauth: agent.oauth_refresher(),
        }
    }

    /// Pings 50 ms apart, free, within `max_idle`.
    fn quick_plan(
        max_pings: u32,
        max_idle: Duration,
    ) -> crate::context::cache_keep_alive::KeepAlivePlan {
        crate::context::cache_keep_alive::KeepAlivePlan {
            ttl: Duration::from_millis(60),
            max_pings,
            max_idle,
            max_cost_usd: None,
            cost: Arc::new(|_, _| Some(0.0)),
            write_price_factor: 1.0,
        }
    }

    #[tokio::test]
    async fn a_keep_alive_refused_401_renews_its_credential_resends_once_and_keeps_warming() {
        use crate::context::cache_keep_alive::{warm, KeepAliveStop};

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = KeyedCacheProvider::new("old-access", "new-access");
        let request = keep_alive_request(provider.clone(), cfg);

        let stop = warm("ka-auth-renew", request, &quick_plan(2, Duration::from_secs(60))).await;

        assert_eq!(stop, KeepAliveStop::PingsSpent);
        assert_eq!(provider.sent_keys(), ["old-access", "new-access", "new-access"]);
        assert_eq!(token_requests(&server).await, 1);
        assert_eq!(stored_anthropic_token(&home).0, "new-access");
    }

    #[tokio::test]
    async fn a_keep_alive_refused_again_after_its_renewal_stops() {
        use crate::context::cache_keep_alive::{warm, KeepAliveStop};

        let (_home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = KeyedCacheProvider::new("old-access", "never-accepted");
        let request = keep_alive_request(provider.clone(), cfg);

        let stop = warm("ka-auth-again", request, &quick_plan(3, Duration::from_secs(60))).await;

        assert_eq!(stop, KeepAliveStop::RequestFailed);
        assert_eq!(provider.sent_keys(), ["old-access", "new-access"]);
        assert_eq!(token_requests(&server).await, 1);
    }

    #[tokio::test]
    async fn a_keep_alive_adopts_a_credential_another_caller_renewed_without_a_refresh() {
        use crate::context::cache_keep_alive::{warm, KeepAliveStop};

        // The turn renewed the token in the store and on the shared provider
        // whilst the keep-alive's request on the old one was out.
        let (_home, server, cfg) = anthropic_oauth_fixture("new-access").await;
        let provider = KeyedCacheProvider::new("old-access", "new-access");
        *provider.renewed_meanwhile.lock().expect("renewal lock") = Some("new-access");
        let request = keep_alive_request(provider.clone(), cfg);

        let stop = warm("ka-auth-adopt", request, &quick_plan(1, Duration::from_secs(60))).await;

        assert_eq!(stop, KeepAliveStop::PingsSpent);
        assert_eq!(provider.sent_keys(), ["old-access", "new-access"]);
        assert_eq!(token_requests(&server).await, 0);
    }

    #[tokio::test]
    async fn a_keep_alive_takes_up_a_token_another_process_stored_without_a_refresh() {
        use crate::context::cache_keep_alive::{warm, KeepAliveStop};

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        let provider = KeyedCacheProvider::new("old-access", "other-access");
        let request = keep_alive_request(provider.clone(), cfg);
        // The turn read the store the provider's token came from; whilst the
        // session idled, another process renewed it.
        request.oauth.refresh_oauth_store_tokens_if_needed().await;
        store_anthropic_token(&home, "other-access", "other-refresh", "2099-01-01T00:00:00Z");

        let stop = warm("ka-auth-other-process", request, &quick_plan(1, Duration::from_secs(60))).await;

        assert_eq!(stop, KeepAliveStop::PingsSpent);
        assert_eq!(provider.sent_keys(), ["old-access", "other-access"]);
        assert_eq!(token_requests(&server).await, 0);
    }

    #[tokio::test]
    async fn a_keep_alive_refreshes_once_when_an_adopted_store_token_still_401s() {
        use crate::context::cache_keep_alive::{warm, KeepAliveStop};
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
        let provider = KeyedCacheProvider::new("old-access", "fresh-access");
        let request = keep_alive_request(provider.clone(), cfg);
        request.oauth.refresh_oauth_store_tokens_if_needed().await;
        store_anthropic_token(&home, "revoked-access", "other-refresh", "2099-01-01T00:00:00Z");

        let stop = warm(
            "ka-auth-adopt-then-refresh",
            request,
            &quick_plan(1, Duration::from_secs(60)),
        )
        .await;

        assert_eq!(stop, KeepAliveStop::PingsSpent);
        assert_eq!(
            provider.sent_keys(),
            ["old-access", "revoked-access", "fresh-access"]
        );
        assert_eq!(token_requests(&server).await, 1);
    }

    #[tokio::test]
    async fn a_keep_alive_cancelled_during_its_renewal_sends_nothing_more() {
        use crate::context::cache_keep_alive::{arm, cancel, forget, remember};
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        let session = "ka-auth-cancel";
        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        // A slow exchange, so the cancel always lands whilst the renewal is still out.
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({
                        "access_token": "new-access",
                        "refresh_token": "new-refresh",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    }))
                    .set_delay(Duration::from_millis(500)),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        let provider = KeyedCacheProvider::new("old-access", "new-access");
        remember(session, keep_alive_request(provider.clone(), cfg));
        arm(session, quick_plan(2, Duration::from_secs(60)));

        // The refused ping is in, so its renewal is under way: a new run starts.
        tokio::time::timeout(Duration::from_secs(10), async {
            while provider.sent_keys().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first ping");
        cancel(session);

        // The renewal runs to the end, so the new refresh token is kept.
        tokio::time::timeout(Duration::from_secs(10), async {
            while stored_anthropic_token(&home).0 != "new-access" {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the renewal is stored");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(provider.sent_keys(), ["old-access"], "no resend after the cancel");
        assert_eq!(token_requests(&server).await, 1);
        forget(session);
    }

    #[tokio::test]
    async fn a_keep_alive_whose_renewal_outlasts_the_idle_cap_is_not_resent() {
        use crate::context::cache_keep_alive::{warm, KeepAliveStop};
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        let (home, server, cfg) = anthropic_oauth_fixture("old-access").await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({
                        "access_token": "new-access",
                        "refresh_token": "new-refresh",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    }))
                    .set_delay(Duration::from_millis(1_500)),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        let provider = KeyedCacheProvider::new("old-access", "new-access");
        let request = keep_alive_request(provider.clone(), cfg);

        // The ping lands 50 ms in; the renewal ends after the 1 s cap.
        let stop = warm("ka-auth-late", request, &quick_plan(2, Duration::from_secs(1))).await;

        assert_eq!(stop, KeepAliveStop::RequestFailed);
        assert_eq!(provider.sent_keys(), ["old-access"]);
        assert_eq!(stored_anthropic_token(&home).0, "new-access");
    }
