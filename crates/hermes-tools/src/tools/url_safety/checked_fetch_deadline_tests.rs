use super::tests::{client_for, spawn_http_sequence, test_opts};
use super::*;
use crate::tools::url_safety::dns_resolver::{SafePublicDnsResolver, DEFAULT_CONNECT_TIMEOUT};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn body_caps_reject_oversized_content_length_and_chunked_stream() {
    let opts = test_opts(Duration::from_secs(5), 4);
    let (a1, _, s1) = spawn_http_sequence(vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n12345".to_vec(),
    ])
    .await;
    let err1 = checked_get(
        &client_for(a1),
        &format!("http://fetch.example.test:{}/cl", a1.port()),
        opts,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        err1,
        CheckedFetchError::ContentLengthExceeded {
            declared: 5,
            max_bytes: 4
        }
    );
    s1.await.unwrap();

    let (a2, _, s2) = spawn_http_sequence(vec![
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\n12345\r\n2\r\nok\r\n0\r\n\r\n"
            .to_vec(),
    ])
    .await;
    let mut resp2 = checked_get(
        &client_for(a2),
        &format!("http://fetch.example.test:{}/ch", a2.port()),
        opts,
    )
    .await
    .unwrap();
    let expected = CheckedFetchError::BodyLimitExceeded {
        received: 5,
        max_bytes: 4,
    };
    assert_eq!(resp2.next_chunk().await, Err(expected.clone()));
    assert_eq!(resp2.next_chunk().await, Err(expected));
    s2.await.unwrap();
}

#[tokio::test]
async fn body_truncation_next_chunk_overflow_and_complete_checks() {
    let opts = test_opts(Duration::from_secs(5), 0);
    let (a1, _, s1) = spawn_http_sequence(vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\nDraft".to_vec(),
    ])
    .await;
    let err1 = checked_get_bytes(
        &client_for(a1),
        &format!("http://fetch.example.test:{}/eof", a1.port()),
        opts,
    )
    .await
    .unwrap_err();
    assert_eq!(err1, CheckedFetchError::Transport("body read failed"));
    s1.await.unwrap();

    let (a2, _, s2) = spawn_http_sequence(vec![
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n1\r\nc\r\n0\r\n\r\n"
            .to_vec(),
    ])
    .await;
    let mut resp = checked_get(
        &client_for(a2),
        &format!("http://fetch.example.test:{}/chunks", a2.port()),
        opts,
    )
    .await
    .unwrap();
    let mut streamed = Vec::new();
    while let Some(chunk) = resp.next_chunk().await.unwrap() {
        streamed.extend_from_slice(&chunk);
    }
    assert_eq!(streamed, b"abc");
    s2.await.unwrap();

    assert_eq!(
        advance_body_len(u64::MAX, 1, 0),
        Err(CheckedFetchError::BodySizeOverflow)
    );
    assert_eq!(
        verify_complete_body(Some(16), 5),
        Err(CheckedFetchError::Transport("truncated response body"))
    );
    assert!(verify_complete_body(Some(5), 5).is_ok());
}

#[test]
fn checked_fetch_error_display_and_debug_redact_secret_canaries() {
    let strict = SafeFetchClient::strict(DEFAULT_CONNECT_TIMEOUT).unwrap();
    let opts = test_opts(Duration::from_secs(5), 64);
    let cred = ["http://", "CANARY_U", ":", "CANARY_P", "@93.184.216.34/x"].concat();
    let cur = Url::parse("https://fetch.example.test/start").unwrap();
    let mut loc_hdr = reqwest::header::HeaderMap::new();
    loc_hdr.insert(
        LOCATION,
        reqwest::header::HeaderValue::from_static("http://127.0.0.1/CANARY_LOC"),
    );
    let canaries = ["CANARY_U", "CANARY_P", "CANARY_URL", "CANARY_LOC"];
    for err in [
        validate_checked_url(&strict, &cred, opts).unwrap_err(),
        validate_checked_url(&strict, "http://127.0.0.1/CANARY_URL", opts).unwrap_err(),
        resolve_redirect_hop(CheckedFetchPolicy::StrictPublic, &cur, &loc_hdr, opts).unwrap_err(),
        CheckedFetchError::InvalidRedirect("missing Location header"),
        CheckedFetchError::TooManyRedirects,
        CheckedFetchError::Timeout,
        CheckedFetchError::HttpStatus(StatusCode::NOT_FOUND),
        CheckedFetchError::ContentLengthExceeded {
            declared: 5,
            max_bytes: 4,
        },
        CheckedFetchError::BodyLimitExceeded {
            received: 5,
            max_bytes: 4,
        },
        CheckedFetchError::BodySizeOverflow,
        CheckedFetchError::ClientBuildFailed,
        CheckedFetchError::Transport("connection failed"),
    ] {
        let cloned = err.clone();
        assert_eq!(err, cloned);
        let disp = err.to_string();
        let dbg = format!("{err:?}");
        assert!(!disp.is_empty() && !dbg.is_empty());
        for c in canaries {
            assert!(!disp.contains(c) && !dbg.contains(c));
        }
    }
}

#[tokio::test]
async fn timeout_overflow_refused_and_blocked_dns_classify_secret_free() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = client_for(SocketAddr::from(([127, 0, 0, 1], port)));
    let url = format!("http://fetch.example.test:{port}/secret?tok=1");

    for timeout in [Duration::MAX, Duration::ZERO] {
        let err = checked_get(&client, &url, test_opts(timeout, 64))
            .await
            .err()
            .unwrap();
        assert_eq!(err, CheckedFetchError::Timeout);
    }

    let err = checked_get(&client, &url, test_opts(Duration::from_secs(5), 64))
        .await
        .err()
        .unwrap();
    assert_eq!(err, CheckedFetchError::Transport("connection failed"));
    assert!(!err.to_string().contains("tok=1") && !format!("{err:?}").contains("tok=1"));

    let blocked = SafePublicDnsResolver::with_lookup(CheckedFetchPolicy::StrictPublic, |_| async {
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], 0))])
    });
    let blocked_client = SafeFetchClient::with_test_resolver(
        CheckedFetchPolicy::StrictPublic,
        Arc::new(blocked),
        DEFAULT_CONNECT_TIMEOUT,
    )
    .unwrap();
    let dns_err = checked_get(
        &blocked_client,
        "http://blocked.example.test/x",
        test_opts(Duration::from_secs(5), 64),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(dns_err, CheckedFetchError::Blocked(msg) if msg.starts_with("URL is invalid"))
    );
}

#[tokio::test]
async fn stalled_dns_enforces_connect_and_total_deadlines_with_invoked_resolver() {
    for (connect_to, total_to, outer_bound) in [
        (
            DEFAULT_CONNECT_TIMEOUT,
            Duration::from_millis(120),
            Duration::from_secs(2),
        ),
        (
            Duration::from_millis(60),
            Duration::from_secs(5),
            Duration::from_secs(1),
        ),
    ] {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_ref = Arc::clone(&hits);
        let stalled =
            SafePublicDnsResolver::with_lookup(CheckedFetchPolicy::StrictPublic, move |_| {
                hits_ref.fetch_add(1, Ordering::SeqCst);
                std::future::pending()
            });
        let client = SafeFetchClient::with_test_resolver(
            CheckedFetchPolicy::StrictPublic,
            Arc::new(stalled),
            connect_to,
        )
        .unwrap();
        let err = tokio::time::timeout(
            outer_bound,
            checked_get(
                &client,
                "http://stalled.example.test/slow",
                test_opts(total_to, 64),
            ),
        )
        .await
        .expect("deadline must fire within outer bound")
        .err()
        .unwrap();
        assert_eq!(err, CheckedFetchError::Timeout);
        assert!(hits.load(Ordering::SeqCst) >= 1);
    }
}

async fn drain_request_headers(sock: &mut tokio::net::TcpStream) {
    let mut req = Vec::new();
    let mut chunk = [0u8; 512];
    let mut eof = false;
    while !eof && !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 8192 {
        let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        eof = n == 0;
        req.extend_from_slice(&chunk[..n]);
    }
}

#[tokio::test]
async fn slow_valid_chunked_body_exceeds_single_monotonic_deadline() {
    let slow_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_addr = slow_srv.local_addr().unwrap();
    let srv_task = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), slow_srv.accept())
            .await
            .unwrap()
            .unwrap();
        drain_request_headers(&mut sock).await;
        let head =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n1\r\na\r\n";
        sock.write_all(head).await.unwrap();
        sock.flush().await.unwrap();
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(90)).await;
            let _ = sock.write_all(b"1\r\nb\r\n").await;
            let _ = sock.flush().await;
        }
        let _ = sock.write_all(b"0\r\n\r\n").await;
    });
    let mut resp = checked_get(
        &client_for(slow_addr),
        &format!("http://fetch.example.test:{}/slow", slow_addr.port()),
        test_opts(Duration::from_millis(240), 64),
    )
    .await
    .unwrap();
    let mut chunks = 0usize;
    let mut last = resp.next_chunk().await;
    while let Ok(Some(c)) = last {
        assert!(!c.is_empty());
        chunks += 1;
        last = resp.next_chunk().await;
    }
    assert_eq!(last, Err(CheckedFetchError::Timeout));
    assert!(chunks >= 2);
    tokio::time::timeout(Duration::from_secs(5), srv_task)
        .await
        .unwrap()
        .unwrap();
}
