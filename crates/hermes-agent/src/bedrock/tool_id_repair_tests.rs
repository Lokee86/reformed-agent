use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct EnvGuard(Vec<(&'static str, Option<String>)>);

impl EnvGuard {
    fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let saved = pairs
            .iter()
            .map(|(k, v)| {
                let prev = std::env::var(k).ok();
                set_env(k, *v);
                (*k, prev)
            })
            .collect();
        Self(saved)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            set_env(k, v.as_deref());
        }
    }
}

fn set_env(key: &str, value: Option<&str>) {
    if let Some(val) = value {
        std::env::set_var(key, val);
    } else {
        std::env::remove_var(key);
    }
}

fn tc(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        function: FunctionCall {
            name: name.into(),
            arguments: arguments.into(),
        },
        extra_content: None,
    }
}

fn delta(index: u32, id: Option<&str>, name: Option<&str>, args: Option<&str>) -> ToolCallDelta {
    ToolCallDelta {
        index,
        id: id.map(str::to_string),
        function: Some(FunctionCallDelta {
            name: name.map(str::to_string),
            arguments: args.map(str::to_string),
        }),
    }
}

fn tool_chunk(calls: Vec<ToolCallDelta>) -> StreamChunk {
    StreamChunk {
        delta: Some(StreamDelta {
            content: None,
            tool_calls: Some(calls),
            extra: None,
        }),
        finish_reason: None,
        usage: None,
    }
}

fn chunk_calls(chunk: &StreamChunk) -> &[ToolCallDelta] {
    chunk
        .delta
        .as_ref()
        .and_then(|d| d.tool_calls.as_deref())
        .expect("chunk tool_calls")
}

fn event_frame(event_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut hdrs = Vec::new();
    for (k, v) in [
        (":message-type", "event"),
        (":event-type", event_type),
        (":content-type", "application/json"),
    ] {
        hdrs.push(k.len() as u8);
        hdrs.extend_from_slice(k.as_bytes());
        hdrs.push(7);
        hdrs.extend_from_slice(&(v.len() as u16).to_be_bytes());
        hdrs.extend_from_slice(v.as_bytes());
    }
    let total = 16 + hdrs.len() + payload.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(&(hdrs.len() as u32).to_be_bytes());
    out.extend_from_slice(&crc32_ieee(&out[..8]).to_be_bytes());
    out.extend_from_slice(&hdrs);
    out.extend_from_slice(payload);
    out.extend_from_slice(&crc32_ieee(&out).to_be_bytes());
    out
}

fn extract_tool_ids(messages: &[Value]) -> (Vec<String>, Vec<String>) {
    let (mut uses, mut results) = (Vec::new(), Vec::new());
    for block in messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
    {
        if let Some(id) = block.pointer("/toolUse/toolUseId").and_then(Value::as_str) {
            uses.push(id.into());
        }
        if let Some(id) = block
            .pointer("/toolResult/toolUseId")
            .and_then(Value::as_str)
        {
            results.push(id.into());
        }
    }
    (uses, results)
}

async fn mount_post(server: &MockServer, route: &str, tpl: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(tpl)
        .mount(server)
        .await;
}

fn claude_provider(base_url: String) -> BedrockProvider {
    BedrockProvider::new()
        .with_model("anthropic.claude")
        .with_base_url(base_url)
}

async fn send_hi(p: &BedrockProvider, model: Option<&str>) -> Result<LlmResponse, AgentError> {
    p.chat_completion(&[Message::user("hi")], &[], None, None, model, None)
        .await
}

async fn stream_hi(
    p: &BedrockProvider,
    model: Option<&str>,
) -> Vec<Result<StreamChunk, AgentError>> {
    p.chat_completion_stream(&[Message::user("hi")], &[], None, None, model, None)
        .collect::<Vec<_>>()
        .await
}

#[test]
fn sanitize_bedrock_tool_use_id_preserves_valid_and_hashes_invalid_deterministically() {
    let exact_64 = "a".repeat(MAX_BEDROCK_TOOL_USE_ID_LEN);
    assert!(
        is_valid_bedrock_tool_use_id("call_123-XYZ") && is_valid_bedrock_tool_use_id(&exact_64)
    );
    for bad in [
        "",
        &"a".repeat(65),
        "functions.read_file:0",
        "call/1",
        "call 1",
        "outil_\u{00e9}:1",
    ] {
        assert!(!is_valid_bedrock_tool_use_id(bad), "should reject {bad}");
    }
    assert_eq!(sanitize_bedrock_tool_use_id("call_123-XYZ"), "call_123-XYZ");
    assert_eq!(sanitize_bedrock_tool_use_id(&exact_64), exact_64);

    let colon = sanitize_bedrock_tool_use_id("foo:bar");
    let slash = sanitize_bedrock_tool_use_id("foo/bar");
    let empty = sanitize_bedrock_tool_use_id("");
    let spaces = sanitize_bedrock_tool_use_id("   ");
    let punct = sanitize_bedrock_tool_use_id(":::");
    let non_ascii = sanitize_bedrock_tool_use_id("outil_\u{00e9}t\u{00e9}:1");
    let long_a = sanitize_bedrock_tool_use_id(&format!("{}a", "x".repeat(79)));
    let long_b = sanitize_bedrock_tool_use_id(&format!("{}b", "x".repeat(79)));
    for id in [
        &colon, &slash, &empty, &spaces, &punct, &non_ascii, &long_a, &long_b,
    ] {
        assert!(is_valid_bedrock_tool_use_id(id), "invalid id: {id}");
    }
    assert_eq!(colon, sanitize_bedrock_tool_use_id("foo:bar"));
    assert!(colon.starts_with("foo_bar_") && colon != slash);
    assert!(empty.starts_with("tool_") && empty != spaces && empty != punct);
    assert_eq!(long_a.len(), MAX_BEDROCK_TOOL_USE_ID_LEN);
    assert_ne!(long_a, long_b);
}

#[test]
fn remapper_handles_duplicates_collisions_orphans_and_already_sanitized_ids() {
    let mut r = ToolUseIdRemapper::new();
    assert_eq!((r.original_id_for("x"), r.wire_id_for("x")), (None, None));
    assert_eq!(r.register_tool_use("call_0_2"), "call_0_2");
    assert_eq!(r.register_tool_use("call_0"), "call_0");
    assert_eq!(r.register_tool_use("call_0"), "call_0_3");
    assert_eq!(r.resolve_tool_result(Some("call_0")), "call_0");
    assert_eq!(r.resolve_tool_result(Some("call_0")), "call_0_3");
    assert_eq!(r.resolve_tool_result(Some("call_0")), "call_0_3");
    assert_eq!(r.original_id_for("call_0_3"), Some("call_0"));
    assert_eq!(r.wire_id_for("call_0"), Some("call_0_3"));

    let max_id = "z".repeat(MAX_BEDROCK_TOOL_USE_ID_LEN);
    assert_eq!(r.register_tool_use(&max_id), max_id);
    let second = r.register_tool_use(&max_id);
    assert_eq!(second.len(), MAX_BEDROCK_TOOL_USE_ID_LEN);
    assert!(second.ends_with("_2") && is_valid_bedrock_tool_use_id(&second));

    let orphan = r.resolve_tool_result(Some("orphan:bad/id"));
    assert!(is_valid_bedrock_tool_use_id(&orphan));
    assert_eq!(r.resolve_tool_result(Some("orphan:bad/id")), orphan);
    assert!(is_valid_bedrock_tool_use_id(&r.resolve_tool_result(None)));

    let w1 = r.register_tool_use("alpha:beta");
    let w2 = r.register_tool_use("alpha:beta");
    assert_ne!(w1, w2);
    assert_eq!(r.resolve_tool_result(Some(&w2)), w2);
    assert_eq!(r.resolve_tool_result(Some(&w1)), w1);
    assert_eq!(r.resolve_tool_result(Some(&w1)), w1);
}

#[test]
fn convert_messages_pairs_cross_provider_invalid_duplicate_and_empty_tool_ids() {
    let long_id = format!("openrouter/{}", "k".repeat(70));
    let mut missing_id = Message::tool_result("", "res d");
    missing_id.tool_call_id = None;
    let raw = vec![
        Message::system("   "),
        Message::user("inspect files"),
        Message::assistant_with_tool_calls(
            None,
            vec![
                tc("functions.read_file:0", "read_file", r#"{"path":"a"}"#),
                tc("call_0", "read_file", r#"{"path":"b"}"#),
                tc("call_0", "read_file", r#"{"path":"c"}"#),
                tc("", "read_file", r#"{"path":"d"}"#),
                tc(&long_id, "read_file", r#"{"path":"e"}"#),
            ],
        ),
        Message::tool_result("functions.read_file:0", "res a"),
        Message::tool_result("call_0", "res b"),
        Message::tool_result("call_0", "res c"),
        missing_id,
        Message::tool_result(&long_id, "res e"),
        Message::assistant_with_tool_calls(None, vec![tc("call_0", "write_file", "{}")]),
        Message::tool_result("call_0", "res f"),
    ];
    let (system, first) = convert_messages_to_bedrock(&raw);
    assert!(system.is_empty());
    assert_eq!(first, convert_messages_to_bedrock(&raw).1);
    let (uses, results) = extract_tool_ids(&first);
    let unique: HashSet<&String> = uses.iter().collect();
    assert_eq!((uses.len(), unique.len()), (6, 6));
    assert_eq!(uses, results);
    assert!(uses.iter().all(|id| is_valid_bedrock_tool_use_id(id)));
    assert_eq!(
        (uses[1].as_str(), uses[2].as_str(), uses[5].as_str()),
        ("call_0", "call_0_2", "call_0_3")
    );
}

#[test]
fn normalize_response_tool_calls_rewrites_duplicates_and_invalid_ids() {
    let mut r = ToolUseIdRemapper::new();
    let _ = r.register_tool_use("call_0");
    let mut plain = Message::assistant("no tools");
    normalize_response_tool_calls(&mut plain, &mut r);
    assert!(plain.tool_calls.is_none());

    let mut msg = Message::assistant_with_tool_calls(
        None,
        vec![
            tc("call_0", "read_file", "{}"),
            tc("provider/tool:9", "search", "{}"),
        ],
    );
    normalize_response_tool_calls(&mut msg, &mut r);
    let calls = msg.tool_calls.expect("normalized calls");
    assert_eq!(calls[0].id, "call_0_2");
    assert!(
        calls[1].id.starts_with("provider_tool_9_") && is_valid_bedrock_tool_use_id(&calls[1].id)
    );
}

#[test]
fn normalize_stream_chunk_tool_ids_tracks_block_indices_and_missing_ids() {
    let mut r = ToolUseIdRemapper::new();
    let mut block_ids = HashMap::new();
    let mut no_delta = StreamChunk {
        delta: None,
        finish_reason: Some("stop".into()),
        usage: None,
    };
    normalize_stream_chunk_tool_ids(&mut no_delta, &mut r, &mut block_ids);

    let mut start = tool_chunk(vec![
        delta(0, Some("stream:bad/1"), Some("read_file"), None),
        delta(1, None, Some("write_file"), None),
        delta(9, None, None, Some("{}")),
    ]);
    normalize_stream_chunk_tool_ids(&mut start, &mut r, &mut block_ids);
    let first_id = chunk_calls(&start)[0].id.clone().expect("sanitized id");
    assert!(is_valid_bedrock_tool_use_id(&first_id));
    assert!(is_valid_bedrock_tool_use_id(
        chunk_calls(&start)[1].id.as_deref().expect("minted id")
    ));
    assert_eq!(chunk_calls(&start)[2].id, None);

    let mut follow = tool_chunk(vec![
        delta(0, None, None, Some("{\"a\":1}")),
        delta(0, Some("stream:bad/1"), None, None),
    ]);
    normalize_stream_chunk_tool_ids(&mut follow, &mut r, &mut block_ids);
    assert_eq!(chunk_calls(&follow)[0].id, None);
    assert_eq!(
        chunk_calls(&follow)[1].id.as_deref(),
        Some(first_id.as_str())
    );
}

#[tokio::test]
async fn bedrock_chat_completion_sanitizes_outbound_and_normalizes_inbound_tool_ids() {
    let _lock = super::tests::bedrock_env_lock().lock().await;
    let _env = EnvGuard::set(&[("AWS_BEARER_TOKEN_BEDROCK", Some("bearer-fixture"))]);
    let server = MockServer::start().await;
    let body = json!({
        "output": {"message": {"role": "assistant", "content": [{
            "toolUse": {"toolUseId": "call_0", "name": "write_file", "input": {"path": "out.txt"}}
        }]}},
        "stopReason": "tool_use",
        "usage": {"inputTokens": 4, "outputTokens": 2}
    });
    let tpl = ResponseTemplate::new(200).set_body_json(body);
    mount_post(&server, "/model/anthropic.claude/converse", tpl).await;

    let provider = claude_provider(server.uri());
    let history = vec![
        Message::user("start"),
        Message::assistant_with_tool_calls(
            None,
            vec![
                tc("provider:call.1", "read_file", "{}"),
                tc("call_0", "read_file", "{}"),
            ],
        ),
        Message::tool_result("provider:call.1", "ok"),
        Message::tool_result("call_0", "ok"),
    ];
    let resp = provider
        .chat_completion(&history, &[], None, None, None, None)
        .await
        .expect("completion");
    assert_eq!(
        resp.message.tool_calls.expect("tool calls")[0].id,
        "call_0_2"
    );

    let recorded = server.received_requests().await.expect("requests");
    let wire: Value = serde_json::from_slice(&recorded[0].body).expect("wire json");
    let (uses, results) = extract_tool_ids(wire["messages"].as_array().expect("messages"));
    assert_eq!(uses, results);
    assert!(uses.iter().all(|id| is_valid_bedrock_tool_use_id(id)));
}

#[tokio::test]
async fn bedrock_converse_and_stream_report_signing_http_and_shape_errors() {
    let _lock = super::tests::bedrock_env_lock().lock().await;
    let _env = EnvGuard::set(&[
        ("AWS_BEARER_TOKEN_BEDROCK", None),
        ("AWS_ACCESS_KEY_ID", Some("fixture-access-id")),
        ("AWS_SECRET_ACCESS_KEY", Some("fixture-secret")),
        ("AWS_SESSION_TOKEN", None),
    ]);
    let bad_url = BedrockProvider::new().with_base_url("file:///bad");
    assert!(matches!(
        send_hi(&bad_url, None).await,
        Err(AgentError::Config(_))
    ));

    let _bearer = EnvGuard::set(&[("AWS_BEARER_TOKEN_BEDROCK", Some("bearer-fixture"))]);
    let server = MockServer::start().await;
    let bad = ResponseTemplate::new(400).set_body_string("bad");
    let shape = ResponseTemplate::new(200).set_body_json(json!({"error": "x"}));
    mount_post(&server, "/model/http-err/converse", bad.clone()).await;
    mount_post(&server, "/model/bad-shape/converse", shape).await;
    mount_post(&server, "/model/stream-err/converse-stream", bad).await;

    let p = BedrockProvider::new().with_base_url(server.uri());
    let e400 = send_hi(&p, Some("http-err")).await.expect_err("400");
    assert!(e400.to_string().contains("400"));
    let eshape = send_hi(&p, Some("bad-shape")).await.expect_err("shape");
    assert!(eshape.to_string().contains("Invalid Bedrock"));
    let s_err = stream_hi(&p, Some("stream-err")).await;
    assert!(matches!(s_err.first(), Some(Err(AgentError::LlmApi(m))) if m.contains("400")));
}

#[tokio::test]
async fn bedrock_stream_normalizes_reused_ids_skips_empty_frames_and_reports_trailing_bytes() {
    let _lock = super::tests::bedrock_env_lock().lock().await;
    let _env = EnvGuard::set(&[("AWS_BEARER_TOKEN_BEDROCK", Some("bearer-fixture"))]);
    let mut body = event_frame("metadata", b"");
    body.extend_from_slice(&event_frame(
        "contentBlockStart",
        br#"{"contentBlockStart":{"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"call_0","name":"read_file"}}}}"#,
    ));
    body.extend_from_slice(&event_frame(
        "messageStop",
        br#"{"messageStop":{"stopReason":"end_turn"}}"#,
    ));
    body.extend_from_slice(&[0x00, 0x01, 0x02, 0x03]);

    let server = MockServer::start().await;
    let tpl = ResponseTemplate::new(200).set_body_raw(body, "application/vnd.amazon.eventstream");
    mount_post(&server, "/model/anthropic.claude/converse-stream", tpl).await;

    let provider = claude_provider(server.uri());
    let history = vec![
        Message::user("go"),
        Message::assistant_with_tool_calls(None, vec![tc("call_0", "read_file", "{}")]),
        Message::tool_result("call_0", "done"),
    ];
    let items = provider
        .chat_completion_stream(&history, &[], None, None, None, None)
        .collect::<Vec<_>>()
        .await;
    let start_chunk = items[0].as_ref().expect("start chunk");
    assert_eq!(chunk_calls(start_chunk)[0].id.as_deref(), Some("call_0_2"));
    assert!(matches!(items.last(), Some(Err(AgentError::LlmApi(m))) if m.contains("trailing")));
}

const TEXT_HI_DELTA: &[u8] =
    br#"{"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"hi"}}}"#;
const BODY_READ_503: &str = "LLM API error: Bedrock API error 503: <body read failed: \
    error decoding response body for url (BASE/model/anthropic.claude/converse)>";

async fn raw_http_provider(response: &'static [u8]) -> BedrockProvider {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _ = socket.read(&mut [0u8; 4096]).await;
        let _ = socket.write_all(response).await;
        let _ = socket.shutdown().await;
    });
    claude_provider(format!("http://{addr}"))
}

#[tokio::test]
async fn bedrock_reports_truncated_reads_and_frame_decode_errors() {
    let mut state = BedrockStreamState::new(ToolUseIdRemapper::new());
    let mut chunks = Vec::new();
    let mut bad_crc = event_frame("metadata", b"{}");
    *bad_crc.last_mut().expect("crc byte") ^= 0xff;
    let crc_err = state.push_bytes(&bad_crc, &mut chunks).expect_err("crc");
    assert!(crc_err.to_string().contains("checksum"));
    let exc = event_frame("validationException", br#"{"message":"bad"}"#);
    let exc_err = state.push_bytes(&exc, &mut chunks).expect_err("exc");
    assert!(exc_err.to_string().contains("400"));

    let _lock = super::tests::bedrock_env_lock().lock().await;
    let _env = EnvGuard::set(&[("AWS_BEARER_TOKEN_BEDROCK", Some("bearer-fixture"))]);
    let raw = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n20\r\ntrunc";
    let trunc = stream_hi(&raw_http_provider(raw).await, None).await;
    assert!(matches!(
        trunc.first(),
        Some(Err(AgentError::LlmApi(m))) if m.contains("ConverseStream read failed")
    ));
    let raw = b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 10\r\n\r\nbad";
    let p503 = raw_http_provider(raw).await;
    let e503 = send_hi(&p503, None).await.expect_err("503").to_string();
    let base = p503.effective_base_url();
    assert_eq!(e503, BODY_READ_503.replace("BASE", &base));
}

#[tokio::test]
async fn bedrock_stream_yields_text_decoded_before_an_exception_in_the_same_read() {
    let _lock = super::tests::bedrock_env_lock().lock().await;
    let _env = EnvGuard::set(&[("AWS_BEARER_TOKEN_BEDROCK", Some("bearer-fixture"))]);
    let mut body = event_frame("contentBlockDelta", TEXT_HI_DELTA);
    body.extend_from_slice(&event_frame("validationException", br#"{"message":"bad"}"#));
    let server = MockServer::start().await;
    let tpl = ResponseTemplate::new(200).set_body_raw(body, "application/vnd.amazon.eventstream");
    mount_post(&server, "/model/anthropic.claude/converse-stream", tpl).await;
    let items = stream_hi(&claude_provider(server.uri()), None).await;
    let text = items[0].as_ref().expect("text chunk").delta.as_ref();
    assert_eq!(text.and_then(|d| d.content.as_deref()), Some("hi"));
    assert!(matches!(
        &items[1..],
        [Err(AgentError::LlmApi(m))] if m == r#"Bedrock API error 400: {"message":"bad"}"#
    ));
}

#[test]
fn sanitize_bedrock_tool_use_id_skips_leading_and_collapses_repeated_separators() {
    let id = sanitize_bedrock_tool_use_id("::a//b");
    assert_eq!(id.rsplit_once('_').map(|(prefix, _)| prefix), Some("a_b"));
}

#[test]
fn remapper_pairs_repeated_invalid_raw_results_in_fifo_order() {
    let mut r = ToolUseIdRemapper::new();
    let w1 = r.register_tool_use("alpha:beta");
    let w2 = r.register_tool_use("alpha:beta");
    assert_eq!(r.resolve_tool_result(Some("alpha:beta")), w1);
    assert_eq!(r.resolve_tool_result(Some("alpha:beta")), w2);
}

#[test]
fn remapper_result_by_wire_id_consumes_that_pending_tool_use() {
    let mut r = ToolUseIdRemapper::new();
    let w1 = r.register_tool_use("alpha:beta");
    let w2 = r.register_tool_use("alpha:beta");
    assert_eq!(r.resolve_tool_result(Some(&w1)), w1);
    assert_eq!(r.resolve_tool_result(Some("alpha:beta")), w2);
}

fn finish_reason_after(event_type: &str, payload: &[u8]) -> Option<String> {
    let mut body = event_frame(event_type, payload);
    body.extend_from_slice(&event_frame(
        "messageStop",
        br#"{"messageStop":{"stopReason":"end_turn"}}"#,
    ));
    let mut state = BedrockStreamState::new(ToolUseIdRemapper::new());
    let mut chunks = Vec::new();
    state.push_bytes(&body, &mut chunks).expect("stream chunks");
    chunks.pop().and_then(|chunk| chunk.finish_reason)
}

#[test]
fn bedrock_stream_keeps_stop_finish_reason_for_text_only_stream() {
    let reason = finish_reason_after("contentBlockDelta", TEXT_HI_DELTA);
    assert_eq!(reason.as_deref(), Some("stop"));
}

#[test]
fn bedrock_stream_maps_stop_to_tool_calls_after_tool_delta() {
    let reason = finish_reason_after(
        "contentBlockStart",
        br#"{"contentBlockStart":{"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"call_0","name":"read_file"}}}}"#,
    );
    assert_eq!(reason.as_deref(), Some("tool_calls"));
}
