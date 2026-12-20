use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

use hermes_core::{LlmProvider, Message, StreamChunk, UsageStats};

use super::{parse_openai_sse_block, parse_openai_sse_chunk};
use crate::provider::GenericProvider;

async fn spawn_raw_sse_server(raw: Vec<u8>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local addr");
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept client");
        let mut req = vec![0u8; 65536];
        let _ = socket.read(&mut req).await;
        let _ = socket.write_all(&raw).await;
        let _ = socket.flush().await;
    });
    format!("http://{addr}/v1")
}

async fn spawn_chunked_sse_server(parts: Vec<Vec<u8>>) -> (String, oneshot::Receiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local addr");
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept client");
        let mut req = vec![0u8; 65536];
        let n = socket.read(&mut req).await.unwrap_or(0);
        let _ = tx.send(String::from_utf8_lossy(&req[..n]).into_owned());
        let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
        let _ = socket.write_all(head).await;
        for part in parts {
            let prefix = format!("{:x}\r\n", part.len());
            let _ = socket.write_all(prefix.as_bytes()).await;
            let _ = socket.write_all(&part).await;
            let _ = socket.write_all(b"\r\n").await;
            let _ = socket.flush().await;
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
    });
    (format!("http://{addr}/v1/"), rx)
}

#[derive(Default)]
struct StreamSummary {
    content: String,
    thinking: String,
    tool_names: Vec<String>,
    finish_reason: Option<String>,
    usage: Option<UsageStats>,
}

fn record_chunk(summary: &mut StreamSummary, chunk: StreamChunk) {
    if let Some(delta) = chunk.delta {
        if let Some(text) = delta.content {
            summary.content.push_str(&text);
        }
        if let Some(thought) = delta
            .extra
            .as_ref()
            .and_then(|value| value.get("thinking"))
            .and_then(|value| value.as_str())
        {
            summary.thinking.push_str(thought);
        }
        if let Some(calls) = delta.tool_calls {
            let names = calls
                .into_iter()
                .filter_map(|call| call.function.and_then(|func| func.name));
            summary.tool_names.extend(names);
        }
    }
    if chunk.finish_reason.is_some() {
        summary.finish_reason = chunk.finish_reason;
    }
    if chunk.usage.is_some() {
        summary.usage = chunk.usage;
    }
}

#[test]
fn typed_sse_chunk_parses_text_deltas_and_escaped_strings() {
    let raw = r#"{"id":"chatcmpl-1","choices":[{"delta":{"content":"line1\n\"quoted\"\\caf\u00e9"},"finish_reason":null}],"usage":null}"#;
    let chunk = parse_openai_sse_chunk(raw)
        .expect("valid text chunk")
        .expect("present chunk");
    assert_eq!(
        chunk.delta.as_ref().and_then(|d| d.content.as_deref()),
        Some("line1\n\"quoted\"\\caf\u{00e9}")
    );
    assert!(chunk
        .delta
        .as_ref()
        .and_then(|d| d.extra.as_ref())
        .is_none());
    assert!(chunk.finish_reason.is_none());
    assert!(chunk.usage.is_none());
}

#[test]
fn typed_sse_chunk_parses_reasoning_and_thinking_fields() {
    let rc = r#"{"choices":[{"delta":{"reasoning_content":"step 1"}}]}"#;
    let rc_chunk = parse_openai_sse_chunk(rc)
        .expect("valid reasoning_content")
        .expect("present chunk");
    assert_eq!(
        rc_chunk.delta.as_ref().and_then(|d| d.extra.as_ref()),
        Some(&serde_json::json!({ "thinking": "step 1" }))
    );

    let fallback = r#"{"choices":[{"delta":{"reasoning_content":"","reasoning":"alt"}}]}"#;
    let fallback_chunk = parse_openai_sse_chunk(fallback)
        .expect("valid fallback reasoning")
        .expect("present chunk");
    assert_eq!(
        fallback_chunk.delta.as_ref().and_then(|d| d.extra.as_ref()),
        Some(&serde_json::json!({ "thinking": "alt" }))
    );

    let thinking =
        r#"{"choices":[{"delta":{"reasoning_content":"","reasoning":"","thinking":"deep"}}]}"#;
    let thinking_chunk = parse_openai_sse_chunk(thinking)
        .expect("valid thinking")
        .expect("present chunk");
    assert_eq!(
        thinking_chunk.delta.as_ref().and_then(|d| d.extra.as_ref()),
        Some(&serde_json::json!({ "thinking": "deep" }))
    );

    let empty_all = r#"{"choices":[{"delta":{"thinking":"","content":"hi"}}]}"#;
    let empty_chunk = parse_openai_sse_chunk(empty_all)
        .expect("valid content with empty thinking")
        .expect("present chunk");
    assert_eq!(
        empty_chunk
            .delta
            .as_ref()
            .and_then(|d| d.content.as_deref()),
        Some("hi")
    );
    assert!(empty_chunk
        .delta
        .as_ref()
        .and_then(|d| d.extra.as_ref())
        .is_none());
}

#[test]
fn typed_sse_chunk_parses_tool_calls_and_skips_missing_index() {
    let raw = r#"{"choices":[{"delta":{"tool_calls":[{"id":"skip-me"},{"index":0,"id":"call_1","function":{"name":"search","arguments":"{\"q\":"}},{"index":0,"function":{"arguments":"\"ok\"}"}},{"index":1,"function":null}]}}]}"#;
    let chunk = parse_openai_sse_chunk(raw)
        .expect("valid tool call chunk")
        .expect("present chunk");
    let calls = chunk.delta.expect("delta").tool_calls.expect("tool_calls");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].index, 0);
    assert_eq!(calls[0].id.as_deref(), Some("call_1"));
    let func0 = calls[0].function.as_ref().expect("function delta 0");
    assert_eq!(func0.name.as_deref(), Some("search"));
    assert_eq!(func0.arguments.as_deref(), Some("{\"q\":"));
    let func1 = calls[1].function.as_ref().expect("function delta 1");
    assert!(func1.name.is_none());
    assert_eq!(func1.arguments.as_deref(), Some("\"ok\"}"));
    assert_eq!(calls[2].index, 1);
    assert!(calls[2].id.is_none());
    assert!(calls[2].function.is_none());
}

#[test]
fn typed_sse_chunk_parses_usage_and_cache_clamping() {
    let clamped = r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":50,"total_tokens":150,"prompt_cache_hit_tokens":95,"prompt_tokens_details":{"cached_tokens":80,"cache_write_tokens":500}}}"#;
    let chunk = parse_openai_sse_chunk(clamped)
        .expect("valid finish and usage")
        .expect("present chunk");
    assert!(chunk.delta.is_none());
    assert_eq!(chunk.finish_reason.as_deref(), Some("stop"));
    let usage = chunk.usage.expect("usage");
    assert_eq!(usage.prompt_tokens, 100);
    assert_eq!(usage.completion_tokens, 50);
    assert_eq!(usage.total_tokens, 150);
    assert_eq!(usage.cache_read_tokens, 80);
    assert_eq!(usage.cache_write_tokens, 20);

    let unclamped = r#"{"choices":[],"usage":{"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":20,"cache_write_tokens":30}}}"#;
    let un_usage = parse_openai_sse_chunk(unclamped)
        .expect("valid unclamped usage")
        .expect("usage chunk")
        .usage
        .expect("usage stats");
    assert_eq!(un_usage.cache_read_tokens, 20);
    assert_eq!(un_usage.cache_write_tokens, 30);

    let deepseek = r#"{"choices":[],"usage":{"prompt_tokens":100,"prompt_cache_hit_tokens":5000}}"#;
    let ds_usage = parse_openai_sse_chunk(deepseek)
        .expect("valid deepseek usage")
        .expect("usage chunk")
        .usage
        .expect("usage stats");
    assert_eq!(ds_usage.cache_read_tokens, 100);
    assert_eq!(ds_usage.cache_write_tokens, 0);
    assert_eq!(ds_usage.completion_tokens, 0);
    assert_eq!(ds_usage.total_tokens, 0);

    let missing_prompt = r#"{"choices":[],"usage":{"completion_tokens":5}}"#;
    let mp_usage = parse_openai_sse_chunk(missing_prompt)
        .expect("valid partial usage")
        .expect("usage chunk")
        .usage
        .expect("usage stats");
    assert_eq!(mp_usage.prompt_tokens, 0);
    assert_eq!(mp_usage.completion_tokens, 5);
}

#[test]
fn typed_sse_chunk_handles_finish_only_empty_shapes_and_malformed_json() {
    let finish_only = r#"{"choices":[{"finish_reason":"length"}]}"#;
    let finish_chunk = parse_openai_sse_chunk(finish_only)
        .expect("valid finish-only chunk")
        .expect("finish-only emits chunk");
    assert!(finish_chunk.delta.is_none());
    assert_eq!(finish_chunk.finish_reason.as_deref(), Some("length"));
    assert!(finish_chunk.usage.is_none());

    let role_only = r#"{"choices":[{"delta":{"role":"assistant"}}]}"#;
    let role_chunk = parse_openai_sse_chunk(role_only)
        .expect("valid role-only chunk")
        .expect("role chunk emits empty delta shell");
    assert!(role_chunk.delta.is_none());
    assert!(role_chunk.finish_reason.is_none());
    assert!(role_chunk.usage.is_none());

    assert!(parse_openai_sse_chunk("")
        .expect("empty data keepalive is skipped cleanly")
        .is_none());
    assert!(parse_openai_sse_chunk(r#"{"choices":[]}"#)
        .expect("empty choices")
        .is_none());
    assert!(parse_openai_sse_chunk(r#"{"choices":[{}]}"#)
        .expect("choice without delta or finish")
        .is_none());

    let non_standard =
        r#"{"choices":[{"delta":{"content":"fallback-ok","reasoning_content":{"nested":true}}}]}"#;
    let fallback_chunk = parse_openai_sse_chunk(non_standard)
        .expect("non-standard valid json falls back cleanly")
        .expect("fallback emits text content");
    assert_eq!(
        fallback_chunk
            .delta
            .as_ref()
            .and_then(|d| d.content.as_deref()),
        Some("fallback-ok")
    );

    assert!(parse_openai_sse_chunk("{not-json").is_err());
}

#[test]
fn untyped_fallback_keeps_reasoning_when_another_field_is_mistyped() {
    let thinking_of = |raw: &str| {
        parse_openai_sse_chunk(raw)
            .expect("valid json")
            .expect("chunk")
            .delta
            .expect("delta")
            .extra
            .expect("extra")["thinking"]
            .clone()
    };
    assert_eq!(
        thinking_of(
            r#"{"choices":[{"delta":{"content":[],"reasoning_content":"plan","reasoning":"x"}}]}"#
        ),
        "plan"
    );
    let mistyped_usage = r#"{"choices":[{"delta":{"content":"hi","reasoning_content":"","reasoning":"why"}}],"usage":{"total_tokens":"7"}}"#;
    assert_eq!(thinking_of(mistyped_usage), "why");
    let chunk = parse_openai_sse_chunk(mistyped_usage)
        .expect("valid json")
        .expect("chunk");
    assert_eq!(
        chunk.delta.and_then(|delta| delta.content).as_deref(),
        Some("hi")
    );
    assert_eq!(
        thinking_of(r#"{"choices":[{"delta":{"tool_calls":{},"thinking":"t"}}]}"#),
        "t"
    );
}

#[test]
fn sse_block_parser_handles_no_space_data_comments_malformed_and_done() {
    let block = concat!(
        ": keep-alive\n",
        "\n",
        "event: message\n",
        "  data:{\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n",
        "data: {bad-json\n",
        "data: {\"choices\":[]}\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"b\"}}]}\n",
        "data:[DONE]\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"ignored\"}}]}\n",
    );
    let parsed = parse_openai_sse_block(block);
    assert!(parsed.done);
    let text: String = parsed
        .chunks
        .into_iter()
        .filter_map(|c| c.delta.and_then(|d| d.content))
        .collect();
    assert_eq!(text, "ab");

    let ongoing = parse_openai_sse_block("data:{\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}");
    assert!(!ongoing.done);
    assert_eq!(ongoing.chunks.len(), 1);
}

#[tokio::test]
async fn generic_sse_stream_handles_crlf_split_no_space_reasoning_tool_and_usage() {
    let part1 = b"data:{\"choices\":[{\"delta\":{\"reasoning_content\":\"plan\"}}]}\r";
    let part2 = concat!(
        "\n\r\n",
        "data:{\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\r\n\r\n",
        "data: {malformed-json}\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\",\"tool_calls\":[{\"index\":0,\"id\":\"call_7\",\"function\":{\"name\":\"ls\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\r\n\r\n",
        "data:{\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16,\"prompt_tokens_details\":{\"cached_tokens\":6}}}\r\n\r\n",
        "data:[DONE]\r\n\r\n",
        "data:{\"choices\":[{\"delta\":{\"content\":\"after-done\"}}]}\r\n\r\n",
    )
    .as_bytes()
    .to_vec();
    let (base_url, req_rx) = spawn_chunked_sse_server(vec![part1.to_vec(), part2]).await;
    let provider = GenericProvider::new(base_url, "test-key", "default-model");
    let mut stream = provider.chat_completion_stream(
        &[Message::user("hi")],
        &[],
        None,
        None,
        Some("override-model"),
        None,
    );

    let mut summary = StreamSummary::default();
    while let Some(item) = stream.next().await {
        record_chunk(&mut summary, item.expect("valid stream chunk"));
    }

    let raw_req = req_rx.await.expect("captured request");
    assert!(raw_req.starts_with("POST /v1/chat/completions HTTP/1.1"));
    assert!(raw_req.contains("\"model\":\"override-model\""));
    assert!(raw_req.contains("\"stream\":true"));
    assert!(raw_req.contains("\"include_usage\":true"));
    assert_eq!(summary.thinking, "plan");
    assert_eq!(summary.content, "hello");
    assert_eq!(summary.tool_names, vec!["ls"]);
    assert_eq!(summary.finish_reason.as_deref(), Some("tool_calls"));
    let usage = summary.usage.expect("usage chunk");
    assert_eq!(usage.total_tokens, 16);
    assert_eq!(usage.cache_read_tokens, 6);
}

#[tokio::test]
async fn generic_sse_stream_flushes_rest_and_handles_clean_eof() {
    let body = "data:{\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\r\n\r\ndata:{\"choices\":[{\"delta\":{\"content\":\"b\"}}]}";
    let raw = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    let url = spawn_raw_sse_server(raw.into_bytes()).await;
    let provider = GenericProvider::new(url, "test-key", "test-model");
    let mut stream =
        provider.chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None);
    let mut out = String::new();
    while let Some(chunk) = stream.next().await {
        if let Some(text) = chunk
            .expect("valid rest chunk")
            .delta
            .and_then(|d| d.content)
        {
            out.push_str(&text);
        }
    }
    assert_eq!(out, "ab");

    let clean_body = "data: {\"choices\":[{\"delta\":{\"content\":\"only\"}}]}\n\n";
    let clean_raw = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{clean_body}",
        clean_body.len()
    );
    let clean_url = spawn_raw_sse_server(clean_raw.into_bytes()).await;
    let clean_provider = GenericProvider::new(clean_url, "test-key", "test-model");
    let chunks: Vec<_> = clean_provider
        .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
        .collect()
        .await;
    assert_eq!(chunks.len(), 1);
    assert_eq!(
        chunks[0]
            .as_ref()
            .expect("clean chunk")
            .delta
            .as_ref()
            .and_then(|d| d.content.as_deref()),
        Some("only")
    );
}

#[tokio::test]
async fn generic_sse_stream_propagates_request_status_and_midstream_errors() {
    let invalid_provider = GenericProvider::new("://invalid-url", "test-key", "test-model");
    let invalid_err = invalid_provider
        .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
        .next()
        .await
        .expect("stream yields request error")
        .expect_err("invalid url must fail");
    assert!(
        invalid_err.to_string().contains("HTTP request failed"),
        "{invalid_err}"
    );

    let err_url = spawn_raw_sse_server(
        b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 4\r\n\r\nbusy".to_vec(),
    )
    .await;
    let err_provider = GenericProvider::new(err_url, "test-key", "test-model");
    let status_err = err_provider
        .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
        .next()
        .await
        .expect("stream yields status error")
        .expect_err("503 must fail");
    assert!(
        status_err
            .to_string()
            .contains("503 Service Unavailable: busy"),
        "{status_err}"
    );

    let cut_url = spawn_raw_sse_server(
        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n20\r\ndata: cut".to_vec(),
    )
    .await;
    let cut_provider = GenericProvider::new(cut_url, "test-key", "test-model");
    let cut_err = cut_provider
        .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
        .next()
        .await
        .expect("stream yields read error")
        .expect_err("truncated chunk must fail");
    assert!(
        cut_err.to_string().contains("Stream read error"),
        "{cut_err}"
    );
}
