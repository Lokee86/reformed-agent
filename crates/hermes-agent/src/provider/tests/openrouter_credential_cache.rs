// Hex-shaped synthetic credentials, so a key copied into the hex cache key would show.
const OR_CACHE_KEY_A: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const OR_CACHE_KEY_B: &str = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";

// Serialises tests that fill or count on the process-global OpenRouter response cache.
static OR_RESPONSE_CACHE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[test]
fn openrouter_cache_key_is_scoped_by_credential_digest() {
    let url = "https://or.example.invalid/api/v1/chat/completions";
    let model = "openai/gpt-4o";
    let body = serde_json::json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    let key = |api_key: &str| OpenRouterProvider::response_cache_key(url, api_key, model, &body);
    let (a, b, none) = (key(OR_CACHE_KEY_A), key(OR_CACHE_KEY_B), key(""));

    assert_eq!(key(OR_CACHE_KEY_A), a, "same credential must share a cache key");
    assert_eq!(key(""), none, "keyless requests must share a cache key");
    assert_ne!(a, b, "different credentials must not share a cache key");
    assert_ne!(a, none, "a keyed request must not share the keyless cache key");
    assert_ne!(b, none, "a keyed request must not share the keyless cache key");

    let mut expected = Sha256::new();
    for part in [url.as_bytes(), &Sha256::digest(OR_CACHE_KEY_A)[..], model.as_bytes()] {
        expected.update((part.len() as u64).to_be_bytes());
        expected.update(part);
        expected.update(b"\n");
    }
    expected.update(serde_json::to_vec(&body).unwrap());
    let a = a.expect("cache key");
    assert_eq!(a, format!("{:x}", expected.finalize()));
    for (cache_key, raw) in [(&a, OR_CACHE_KEY_A), (&b.unwrap(), OR_CACHE_KEY_B)] {
        assert!(!cache_key.contains(raw), "raw credential leaked into cache key");
    }
}

fn or_cache_reply(content: &str) -> wiremock::ResponseTemplate {
    wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "model": "openai/gpt-4o",
        "choices": [{
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }]
    }))
}

async fn mount_or_credential_replies(server: &wiremock::MockServer) {
    use wiremock::matchers::{header, method, path};
    use wiremock::Mock;

    for (raw, content) in [(OR_CACHE_KEY_A, "reply-a"), (OR_CACHE_KEY_B, "reply-b")] {
        Mock::given(method("POST"))
            .and(path("/api/v1/chat/completions"))
            .and(header("authorization", format!("Bearer {raw}").as_str()))
            .respond_with(or_cache_reply(content))
            .with_priority(1)
            .mount(server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .respond_with(or_cache_reply("reply-keyless"))
        .mount(server)
        .await;
}

fn or_cache_provider(server: &wiremock::MockServer, api_key: &str) -> OpenRouterProvider {
    let mut provider = OpenRouterProvider::new(api_key);
    provider.inner = provider
        .inner
        .with_base_url(format!("{}/api/v1", server.uri()));
    provider.inner.client = Arc::new(Mutex::new(
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
    ));
    provider
}

#[tokio::test]
async fn openrouter_cache_is_not_shared_across_credentials_at_one_endpoint() {
    let _cache_guard = OR_RESPONSE_CACHE_LOCK.lock().await;
    let server = wiremock::MockServer::start().await;
    mount_or_credential_replies(&server).await;
    let provider = |api_key: &str| or_cache_provider(&server, api_key);
    let (p_a, p_b, p_none) = (
        provider(OR_CACHE_KEY_A),
        provider(OR_CACHE_KEY_B),
        provider(""),
    );
    let messages = [Message::user(format!("or-cred-{}", uuid::Uuid::new_v4()))];
    let cache = serde_json::json!({"response_cache": {"enabled": true, "ttl_secs": 120}});

    for (prov, expected, requests) in [
        (&p_a, "reply-a", 1),
        (&p_a, "reply-a", 1),
        (&p_b, "reply-b", 2),
        (&p_b, "reply-b", 2),
        (&p_none, "reply-keyless", 3),
        (&p_none, "reply-keyless", 3),
        (&p_a, "reply-a", 3),
    ] {
        let completion = prov
            .chat_completion(&messages, &[], None, None, None, Some(&cache))
            .await
            .unwrap();
        assert_eq!(completion.message.content.as_deref(), Some(expected));
        assert_eq!(server.received_requests().await.unwrap().len(), requests);
    }

    let stored = OPENROUTER_RESPONSE_CACHE.get().expect("cache populated");
    for cache_key in stored.lock_or_recover().entries.keys() {
        for raw in [OR_CACHE_KEY_A, OR_CACHE_KEY_B] {
            assert!(!cache_key.contains(raw), "raw credential stored in cache");
        }
    }
}

#[tokio::test]
async fn openrouter_provider_covers_cache_controls_and_eviction() {
    let _cache_guard = OR_RESPONSE_CACHE_LOCK.lock().await;
    assert!(OpenRouterProvider::is_truthy_flag("true"));
    assert!(!OpenRouterProvider::is_truthy_flag("false"));

    let ctrl = OpenRouterProvider::parse_response_cache_control(Some(&serde_json::json!({
        "response_cache_enabled": true,
        "response_cache_clear": true,
        "response_cache_ttl_secs": 42,
        "response_cache": false
    })));
    assert!(!ctrl.enabled);
    assert!(ctrl.clear);
    assert_eq!(ctrl.ttl_secs, 42);
    let _ = OpenRouterProvider::parse_response_cache_control(Some(&serde_json::json!({
        "response_cache": {}
    })));

    // Expired cache entry (line 230) and cache eviction (lines 252-254).
    let sample = LlmResponse {
        message: Message::assistant("ok"),
        usage: None,
        model: "m".into(),
        finish_reason: Some("stop".into()),
    };
    {
        let cache = OPENROUTER_RESPONSE_CACHE
            .get_or_init(|| Mutex::new(OpenRouterResponseCache::default()));
        let mut guard = cache.lock().unwrap();
        guard.entries.insert(
            "expired-k".into(),
            OpenRouterResponseCacheEntry {
                response: sample.clone(),
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
    }
    assert!(OpenRouterProvider::response_cache_get("expired-k").is_none());
    let max_entries = OpenRouterProvider::openrouter_response_cache_max_entries();
    for i in 0..=max_entries {
        OpenRouterProvider::response_cache_insert(format!("evict-k-{i}"), &sample, 60);
    }
}

#[tokio::test]
async fn openrouter_cache_clear_drops_the_scoped_entry_and_refills_it() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let _cache_guard = OR_RESPONSE_CACHE_LOCK.lock().await;
    let server = wiremock::MockServer::start().await;
    // Each reply is served once, in priority order, then "reply-newest" for the rest.
    for (priority, reply) in [
        (1, or_cache_reply("reply-old")),
        (2, ResponseTemplate::new(400)),
        (3, or_cache_reply("reply-new")),
    ] {
        Mock::given(method("POST"))
            .and(path("/api/v1/chat/completions"))
            .respond_with(reply)
            .up_to_n_times(1)
            .with_priority(priority)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .respond_with(or_cache_reply("reply-newest"))
        .mount(&server)
        .await;
    let provider = or_cache_provider(&server, OR_CACHE_KEY_A);
    let messages = [Message::user(format!("or-clear-{}", uuid::Uuid::new_v4()))];
    let on = serde_json::json!({"response_cache": {"enabled": true, "ttl_secs": 120}});
    let clear = serde_json::json!({"response_cache": {"enabled": true, "clear": true}});

    // A failed clear must still drop the stale entry; a successful one refills it.
    for (extra, expected, requests) in [
        (&on, Some("reply-old"), 1),
        (&on, Some("reply-old"), 1),
        (&clear, None, 2),
        (&on, Some("reply-new"), 3),
        (&clear, Some("reply-newest"), 4),
        (&on, Some("reply-newest"), 4),
    ] {
        let reply = provider
            .chat_completion(&messages, &[], None, None, None, Some(extra))
            .await
            .ok()
            .and_then(|completion| completion.message.content);
        assert_eq!(reply.as_deref(), expected);
        assert_eq!(server.received_requests().await.unwrap().len(), requests);
    }
}
