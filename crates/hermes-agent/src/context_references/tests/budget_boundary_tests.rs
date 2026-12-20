//! Boundary inputs for the token, body-size and redirect budgets of `@url`
//! context references.

use std::path::Path;
use std::time::Duration;

use crate::context_references::tests::url_fetch_tests::{client_for, spawn_http_sequence};
use crate::context_references::url_fetch::{advance_body_len, fetch_url_bytes, UrlFetchOptions};
use crate::context_references::url_policy::UrlFetchError;
use crate::context_references::{
    finalize_context_result, preprocess_with_url_budget, ContextReferenceResult, ExpandedContext,
    PreprocessTarget, UrlExpansionBudget,
};

fn finalize(context_length: u64, injected_tokens: u64) -> ContextReferenceResult {
    let expanded = ExpandedContext {
        references: Vec::new(),
        warnings: Vec::new(),
        blocks: vec!["block".to_string()],
        injected_tokens,
    };
    finalize_context_result("msg", context_length, expanded)
}

fn soft_warned(result: &ContextReferenceResult) -> bool {
    result.warnings.iter().any(|w| w.contains("25% soft limit"))
}

#[test]
fn token_limits_apply_only_when_nonzero_and_strictly_exceeded() {
    // A context of 1 token rounds both limits to 0, which disables them.
    let tiny = finalize(1, 5);
    assert!(!tiny.blocked && tiny.expanded && tiny.warnings.is_empty());
    // A context of 3 gives a hard limit of 1 and a disabled soft limit.
    let no_soft = finalize(3, 1);
    assert!(!no_soft.blocked && no_soft.warnings.is_empty());
    // A context of 8 gives a soft limit of 2 and a hard limit of 4.
    let at_soft = finalize(8, 2);
    assert!(!at_soft.blocked && !soft_warned(&at_soft));
    let over_soft = finalize(8, 3);
    assert!(!over_soft.blocked && soft_warned(&over_soft));
    let at_hard = finalize(8, 4);
    assert!(!at_hard.blocked && at_hard.expanded && soft_warned(&at_hard));
    let over_hard = finalize(8, 5);
    assert!(over_hard.blocked && !over_hard.expanded);
}

#[tokio::test]
async fn default_body_limit_admits_exactly_512_kib() {
    let body = "a".repeat(512 * 1024);
    let responses = vec![
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 524289\r\nConnection: close\r\n\r\n".to_vec(),
    ];
    let (addr, _, srv) = spawn_http_sequence(responses).await;
    let port = addr.port();
    let msg = format!(
        "@url:http://fetch.example.test:{port}/fits @url:http://fetch.example.test:{port}/over"
    );
    let mut budget = UrlExpansionBudget::default_budget();
    budget.client = Some(client_for(addr));
    let target = PreprocessTarget {
        cwd: Path::new("."),
        context_length: 1_000_000,
        allowed_root: None,
    };
    let res = preprocess_with_url_budget(&msg, target, budget).await;
    srv.await.unwrap();
    let size_warnings = res
        .warnings
        .iter()
        .filter(|w| *w == "@url: response exceeds size limit")
        .count();
    assert_eq!(size_warnings, 1, "warnings: {:?}", res.warnings);
}

#[tokio::test]
async fn zero_byte_limit_means_unlimited_for_declared_and_streamed_bodies() {
    assert_eq!(advance_body_len(0, 5, 0), Ok(5));
    assert_eq!(advance_body_len(4, 1, 5), Ok(5));
    assert_eq!(
        advance_body_len(5, 1, 5),
        Err(UrlFetchError::BodyLimitExceeded {
            received: 6,
            max_bytes: 5
        })
    );
    let responses =
        vec![b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n1234".to_vec()];
    let (addr, _, srv) = spawn_http_sequence(responses).await;
    let url = format!("http://fetch.example.test:{}/any", addr.port());
    let got = fetch_url_bytes(
        &client_for(addr),
        &url,
        UrlFetchOptions::new(0),
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(got.unwrap(), b"1234");
    srv.await.unwrap();
}

#[tokio::test]
async fn zero_byte_limit_streams_a_chunked_body_past_the_default_limit() {
    // No Content-Length, so only the streamed byte count could stop the read.
    let mut raw =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    let mut expected = Vec::new();
    for fill in *b"abc" {
        let chunk = vec![fill; 256 * 1024];
        raw.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        raw.extend_from_slice(&chunk);
        raw.extend_from_slice(b"\r\n");
        expected.extend_from_slice(&chunk);
    }
    raw.extend_from_slice(b"0\r\n\r\n");
    assert!(expected.len() > 512 * 1024);
    let (addr, _, srv) = spawn_http_sequence(vec![raw]).await;
    let url = format!("http://fetch.example.test:{}/big", addr.port());
    let got = fetch_url_bytes(
        &client_for(addr),
        &url,
        UrlFetchOptions::new(0),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    srv.await.unwrap();
    assert_eq!(got.len(), expected.len());
    assert!(
        got == expected,
        "chunked body arrived incomplete or out of order"
    );
}

#[tokio::test]
async fn redirect_past_the_limit_is_not_followed_or_resolved() {
    // The Location would be blocked if it were resolved; past the limit it is
    // never read, so the error is the redirect count.
    let responses = vec![
        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/\r\nConnection: close\r\n\r\n".to_vec(),
    ];
    let (addr, seen, srv) = spawn_http_sequence(responses).await;
    let mut opts = UrlFetchOptions::new(64);
    opts.max_redirects = 0;
    let url = format!("http://fetch.example.test:{}/start", addr.port());
    let err = fetch_url_bytes(&client_for(addr), &url, opts, Duration::from_secs(5))
        .await
        .unwrap_err();
    assert_eq!(err, UrlFetchError::TooManyRedirects);
    srv.await.unwrap();
    assert_eq!(seen.lock().await.len(), 1);
}
