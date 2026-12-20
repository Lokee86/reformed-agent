use super::*;
use futures::stream::BoxStream;
use futures::StreamExt;
use hermes_core::{AgentError, LlmResponse, StreamChunk};

/// Answers every request with fixed cache usage and records the requests.
struct CacheProvider {
    calls: Mutex<Vec<(Vec<Message>, Option<u32>)>>,
    usage: Option<UsageStats>,
}

impl CacheProvider {
    fn new(read: u64, write: u64) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            usage: Some(usage(read, write)),
        })
    }

    fn calls(&self) -> Vec<(Vec<Message>, Option<u32>)> {
        self.calls.lock().expect("calls").clone()
    }
}

#[async_trait::async_trait]
impl LlmProvider for CacheProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        _tools: &[ToolSchema],
        max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        self.calls
            .lock()
            .expect("calls")
            .push((messages.to_vec(), max_tokens));
        Ok(LlmResponse {
            message: Message::assistant("."),
            usage: self.usage.clone(),
            model: "claude-test".to_string(),
            finish_reason: Some("max_tokens".to_string()),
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
        futures::stream::empty().boxed()
    }
}

fn usage(read: u64, write: u64) -> UsageStats {
    UsageStats {
        prompt_tokens: read + write + 10,
        completion_tokens: 1,
        total_tokens: read + write + 11,
        estimated_cost: None,
        cache_read_tokens: read,
        cache_write_tokens: write,
    }
}

fn request(provider: Arc<CacheProvider>, model: &str, extra_body: Option<Value>) -> CachedRequest {
    CachedRequest {
        provider,
        messages: vec![Message::system("stable"), Message::user("hello")],
        tools: Vec::new(),
        model: model.to_string(),
        extra_body,
        usage: usage(0, 50_000),
        sent_at: tokio::time::Instant::now(),
        provider_name: String::new(),
        oauth: OAuthRefresher {
            tokens_path: std::path::PathBuf::new(),
            runtime_providers: HashMap::new(),
            oauth_refresh_backoff: Arc::default(),
        },
    }
}

/// $1 per million prompt tokens, whatever their cache state.
fn plan(max_pings: u32, max_idle_minutes: u64, max_cost_usd: Option<f64>) -> KeepAlivePlan {
    KeepAlivePlan {
        ttl: Duration::from_secs(300),
        max_pings,
        max_idle: Duration::from_secs(max_idle_minutes * 60),
        max_cost_usd,
        cost: Arc::new(|u, _| Some(u.prompt_tokens as f64 / 1_000_000.0)),
        write_price_factor: 1.0,
    }
}

#[tokio::test(start_paused = true)]
async fn pings_at_five_sixths_of_the_ttl_with_a_one_token_cap_until_the_budget_is_spent() {
    let provider = CacheProvider::new(50_000, 0);
    let started = tokio::time::Instant::now();
    let stop = warm(
        "ka-pings",
        request(provider.clone(), "claude-test", None),
        &plan(2, 60, None),
    )
    .await;
    assert_eq!(stop, KeepAliveStop::PingsSpent);
    // 2 pings at 250 s each.
    assert_eq!(started.elapsed(), Duration::from_secs(500));
    let calls = provider.calls();
    assert_eq!(calls.len(), 2);
    for (messages, max_tokens) in &calls {
        assert_eq!(*max_tokens, Some(1));
        assert_eq!(messages.len(), 2, "the last request, replayed as sent");
        assert_eq!(messages[1].content.as_deref(), Some("hello"));
    }
}

#[tokio::test(start_paused = true)]
async fn the_first_ping_is_timed_from_when_the_request_was_sent() {
    let provider = CacheProvider::new(50_000, 0);
    let request = request(provider.clone(), "claude-test", None);
    // The run ends 60 s after its last request was sent.
    tokio::time::advance(Duration::from_secs(60)).await;
    let run_end = tokio::time::Instant::now();
    let stop = warm("ka-sent", request, &plan(1, 60, None)).await;
    assert_eq!(stop, KeepAliveStop::PingsSpent);
    assert_eq!(run_end.elapsed(), Duration::from_secs(190));
    assert_eq!(provider.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_full_map_evicts_the_session_sent_first() {
    let provider = CacheProvider::new(50_000, 0);
    let mut last = HashMap::new();
    for session in ["b", "a", "c"] {
        last.insert(
            session.to_string(),
            request(provider.clone(), "claude-test", None),
        );
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    assert_eq!(oldest_session(&last).as_deref(), Some("b"));
    let evicted = remember_in(
        &mut last,
        "d",
        request(provider.clone(), "claude-test", None),
        3,
    );
    assert_eq!(
        evicted.as_deref(),
        Some("b"),
        "the caller cancels its keep-alive"
    );
    assert!(!last.contains_key("b"));
    assert_eq!(
        remember_in(&mut last, "d", request(provider, "claude-test", None), 3),
        None,
        "a known session replaces its own entry"
    );
}

#[tokio::test(start_paused = true)]
async fn a_reply_without_usage_stops_after_one_ping() {
    let provider = Arc::new(CacheProvider {
        calls: Mutex::new(Vec::new()),
        usage: None,
    });
    let stop = warm(
        "ka-no-usage",
        request(provider.clone(), "claude-test", None),
        &plan(3, 60, None),
    )
    .await;
    assert_eq!(stop, KeepAliveStop::RequestFailed);
    assert_eq!(provider.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_ping_that_misses_ends_warming() {
    let provider = CacheProvider::new(0, 50_000);
    let stop = warm(
        "ka-miss",
        request(provider.clone(), "claude-test", None),
        &plan(5, 60, None),
    )
    .await;
    assert_eq!(stop, KeepAliveStop::Missed);
    assert_eq!(provider.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_idle_cap_stops_pings_that_would_land_after_it() {
    let provider = CacheProvider::new(50_000, 0);
    // 10 minutes: pings at 250 s and 500 s fit, the third (750 s) does not.
    let stop = warm(
        "ka-idle",
        request(provider.clone(), "claude-test", None),
        &plan(12, 10, None),
    )
    .await;
    assert_eq!(stop, KeepAliveStop::IdleCap);
    assert_eq!(provider.calls().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn no_ping_is_sent_whose_worst_case_would_pass_the_cost_cap() {
    let provider = CacheProvider::new(50_000, 0);
    // Worst case per ping 0.05 USD (the 50,000-token prefix written again).
    // Cap 0.12: 2 pings fit, the third would not.
    let stop = warm(
        "ka-cost",
        request(provider.clone(), "claude-test", None),
        &plan(12, 240, Some(0.12)),
    )
    .await;
    assert_eq!(stop, KeepAliveStop::CostCap);
    assert_eq!(provider.calls().len(), 2);

    let unpriced = CacheProvider::new(50_000, 0);
    let mut no_price = plan(3, 60, None);
    no_price.cost = Arc::new(|_, _| None);
    let stop = warm(
        "ka-price",
        request(unpriced.clone(), "claude-test", None),
        &no_price,
    )
    .await;
    assert_eq!(stop, KeepAliveStop::UnknownPrice);
    assert!(unpriced.calls().is_empty());

    // The 1-hour write price: 0.08 per ping, so a 0.12 cap allows 1.
    let hour = CacheProvider::new(50_000, 0);
    let mut one_hour = plan(12, 240, Some(0.12));
    one_hour.write_price_factor = 1.6;
    let stop = warm(
        "ka-hour",
        request(hour.clone(), "claude-test", None),
        &one_hour,
    )
    .await;
    assert_eq!(stop, KeepAliveStop::CostCap);
    assert_eq!(hour.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn rearming_replaces_the_pending_ping_and_forgetting_prevents_another() {
    let session = "ka-replace";
    let first = CacheProvider::new(50_000, 0);
    remember(session, request(first.clone(), "claude-test", None));
    arm(session, plan(3, 60, None));
    tokio::time::sleep(Duration::from_secs(1)).await;

    let second = CacheProvider::new(50_000, 0);
    remember(session, request(second.clone(), "claude-test", None));
    arm(session, plan(1, 60, None));
    tokio::time::sleep(Duration::from_secs(260)).await;
    assert!(first.calls().is_empty());
    assert_eq!(second.calls().len(), 1);
    assert!(!ARMED.lock().unwrap().contains_key(session));

    forget(session);
    arm(session, plan(1, 60, None));
    tokio::time::sleep(Duration::from_secs(260)).await;
    assert_eq!(second.calls().len(), 1);
}

#[test]
fn an_empty_session_or_missing_runtime_never_arms_a_ping() {
    let provider = CacheProvider::new(50_000, 0);
    remember("", request(provider.clone(), "claude-test", None));
    assert!(!LAST_REQUEST.lock().unwrap().contains_key(""));

    let session = "ka-no-runtime";
    remember(session, request(provider.clone(), "claude-test", None));
    arm(session, plan(1, 60, None));
    assert!(!ARMED.lock().unwrap().contains_key(session));
    assert!(provider.calls().is_empty());
    forget(session);
}

#[tokio::test(start_paused = true)]
async fn arm_sends_nothing_when_off_or_unwarmable_and_a_new_run_cancels_it() {
    let session = "ka-arm";
    for (model, extra, pings) in [
        ("claude-test", None, 0),
        ("gpt-6.2", None, 3),
        (
            "claude-test",
            Some(serde_json::json!({"thinking": {"type": "enabled", "budget_tokens": 2048}})),
            3,
        ),
    ] {
        let provider = CacheProvider::new(50_000, 0);
        remember(session, request(provider.clone(), model, extra));
        arm(session, plan(pings, 60, None));
        tokio::time::sleep(Duration::from_secs(7_200)).await;
        assert!(provider.calls().is_empty(), "{model} pings={pings}");
    }

    let small = CacheProvider::new(50_000, 0);
    let mut tiny = request(small.clone(), "claude-test", None);
    tiny.usage = usage(0, MIN_CACHED_PREFIX_TOKENS - 1);
    remember(session, tiny);
    arm(session, plan(3, 60, None));
    tokio::time::sleep(Duration::from_secs(7_200)).await;
    assert!(
        small.calls().is_empty(),
        "a prefix under the cacheable floor"
    );

    let provider = CacheProvider::new(50_000, 0);
    remember(session, request(provider.clone(), "claude-test", None));
    arm(session, plan(3, 60, None));
    tokio::time::sleep(Duration::from_secs(260)).await;
    assert_eq!(provider.calls().len(), 1, "first ping at 250 s");
    cancel(session);
    tokio::time::sleep(Duration::from_secs(7_200)).await;
    assert_eq!(provider.calls().len(), 1, "a new run cancels the rest");
    forget(session);
}

#[tokio::test(start_paused = true)]
async fn remember_eviction_aborts_evicted_sessions_armed_task() {
    let first = "ka-evict-first";
    let first_provider = CacheProvider::new(50_000, 0);
    remember(first, request(first_provider.clone(), "claude-test", None));
    arm(first, plan(3, 60, None));
    let mut extras = Vec::with_capacity(SESSIONS_MAX + 2);
    for i in 0..=SESSIONS_MAX {
        tokio::time::advance(Duration::from_millis(2)).await;
        let id = format!("ka-evict-fill-{i}");
        let p = CacheProvider::new(50_000, 0);
        remember(&id, request(p, "claude-test", None));
        extras.push(id);
    }
    tokio::time::sleep(Duration::from_secs(7_200)).await;
    assert!(
        first_provider.calls().is_empty(),
        "evicting the armed session must abort its keep-alive task"
    );
    forget(first);
    for id in extras {
        forget(&id);
    }
}
