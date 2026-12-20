use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use crate::auth::{McpAuthProvider, OAuthConfig};
use crate::client::ResourceInfo;
use crate::http_security::{
    build_pinned_resource_client, ResourceReadLimits, OAUTH_TOKEN_MAX_BYTES,
    RESOURCE_CONNECT_TIMEOUT,
};
use crate::http_security_tests::{redirect_reply, url_with_userinfo, write_chunked_reply};
use crate::server::fetch_bounded_resource_response;
use crate::transport::{HttpSseTransport, HttpTransport, McpTransport};
use crate::McpError;

pub(crate) async fn accept_http_request(listener: &TcpListener) -> (tokio::net::TcpStream, String) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    let mut content_len = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await.unwrap();
        if n == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        head.push_str(&line);
    }
    if content_len > 0 {
        let mut drain = vec![0u8; content_len];
        let _ = reader.read_exact(&mut drain).await;
    }
    (reader.into_inner(), head.to_ascii_lowercase())
}

#[tokio::test]
async fn http_transport_validates_urls_preserves_health_semantics_and_fallback() {
    for bad in [
        "http://example.com/mcp".to_string(),
        url_with_userinfo("https", "user", Some("pass"), "example.com/mcp"),
        url_with_userinfo("http", "user", None, "127.0.0.1:9999/mcp"),
    ] {
        let mut t = HttpTransport::new(&bad, Some("secret".into()));
        assert!(matches!(t.start().await, Err(McpError::Config(_))), "{bad}");
        assert!(
            matches!(t.send(json!({"id": 1})).await, Err(McpError::Config(_))),
            "{bad}"
        );
    }

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());

    let mut t1 = HttpTransport::new(&url, None);
    let serve_404 = async {
        let (mut s, head) = accept_http_request(&server).await;
        assert!(head.starts_with("get /mcp/health "), "{head}");
        s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    };
    let (r1, ()) = tokio::join!(t1.start(), serve_404);
    r1.expect("non-redirect 404 health response is reachable");

    let mut t2 = HttpTransport::new(&url, None);
    let serve_fallback = async {
        let (s_drop, head1) = accept_http_request(&server).await;
        assert!(head1.starts_with("get /mcp/health "), "{head1}");
        drop(s_drop);
        let (mut s_base, head2) = accept_http_request(&server).await;
        assert!(head2.starts_with("get /mcp "), "{head2}");
        s_base
            .write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    };
    let (r2, ()) = tokio::join!(t2.start(), serve_fallback);
    r2.expect("fallback probe to base URL succeeds on non-redirect status");
}

#[tokio::test]
async fn http_transport_follows_same_origin_redirects_with_loopback_bearer_token() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_base = format!("http://{}", origin.local_addr().unwrap());
    let mut transport = HttpTransport::new(&format!("{origin_base}/mcp"), Some("tok-123".into()));
    let ok_json =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

    let serve_ok = async {
        let (mut s1, _) = accept_http_request(&origin).await;
        let r1 = redirect_reply(
            "307 Temporary Redirect",
            &format!("{origin_base}/healthz"),
            "",
        );
        s1.write_all(r1.as_bytes()).await.unwrap();
        let (mut s2, h2) = accept_http_request(&origin).await;
        assert!(h2.starts_with("get /healthz "), "{h2}");
        s2.write_all(ok_json).await.unwrap();

        let (mut s3, _) = accept_http_request(&origin).await;
        let r2 = redirect_reply(
            "307 Temporary Redirect",
            &format!("{origin_base}/message-v2"),
            "",
        );
        s3.write_all(r2.as_bytes()).await.unwrap();
        let (mut s4, h4) = accept_http_request(&origin).await;
        assert!(h4.starts_with("post /message-v2 "), "{h4}");
        assert!(h4.contains("authorization: bearer tok-123"), "{h4}");
        s4.write_all(ok_json).await.unwrap();
    };
    let run_ok = async {
        transport.start().await.unwrap();
        transport.send(json!({"id": 1})).await.unwrap();
        assert_eq!(transport.receive().await.unwrap(), json!({}));
    };
    tokio::join!(serve_ok, run_ok);
}

#[tokio::test]
async fn http_transport_blocks_foreign_307_308_userinfo_redirects_and_11th_hop() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_base = format!("http://{}", origin.local_addr().unwrap());
    let foreign_loc = format!("http://{}/steal", foreign.local_addr().unwrap());
    let userinfo_loc = url_with_userinfo(
        "http",
        "u",
        Some("p"),
        &format!("{}/moved", origin.local_addr().unwrap()),
    );
    let mut transport = HttpTransport::new(&format!("{origin_base}/mcp"), Some("tok-123".into()));

    for (status, loc) in [
        ("307 Temporary Redirect", foreign_loc.as_str()),
        ("308 Permanent Redirect", foreign_loc.as_str()),
        ("307 Temporary Redirect", userinfo_loc.as_str()),
    ] {
        let reply = redirect_reply(status, loc, "");
        let serve = async {
            let (mut s, _) = accept_http_request(&origin).await;
            s.write_all(reply.as_bytes()).await.unwrap();
        };
        let (res, ()) = tokio::join!(transport.send(json!({"id": 2})), serve);
        assert!(matches!(res, Err(McpError::ConnectionError(_))), "{res:?}");
    }

    let serve_hops = async {
        for hop in 1..=11 {
            let (mut s, _) = accept_http_request(&origin).await;
            let r = redirect_reply(
                "307 Temporary Redirect",
                &format!("{origin_base}/hop-{hop}"),
                "",
            );
            s.write_all(r.as_bytes()).await.unwrap();
        }
    };
    let (r_hops, ()) = tokio::join!(transport.send(json!({"id": 9})), serve_hops);
    assert!(matches!(r_hops, Err(McpError::ConnectionError(_))));
    assert!(
        tokio::time::timeout(Duration::from_millis(150), foreign.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn http_and_sse_transports_reject_stopped_3xx_probes_with_zero_foreign_hits() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_base = format!("http://{}", origin.local_addr().unwrap());
    let foreign_loc = format!("http://{}/steal", foreign.local_addr().unwrap());
    let r307 = redirect_reply("307 Temporary Redirect", &foreign_loc, "");
    let r308 = redirect_reply("308 Permanent Redirect", &foreign_loc, "");

    let mut t_health = HttpTransport::new(&format!("{origin_base}/mcp"), None);
    let (r1, ()) = tokio::join!(t_health.start(), async {
        let (mut s, _) = accept_http_request(&origin).await;
        s.write_all(r307.as_bytes()).await.unwrap();
    });
    assert!(matches!(r1, Err(McpError::ConnectionError(_))));

    let mut t_fallback = HttpTransport::new(&format!("{origin_base}/mcp"), None);
    let (r2, ()) = tokio::join!(t_fallback.start(), async {
        let (s_drop, _) = accept_http_request(&origin).await;
        drop(s_drop);
        let (mut s_base, _) = accept_http_request(&origin).await;
        s_base.write_all(r308.as_bytes()).await.unwrap();
    });
    assert!(matches!(r2, Err(McpError::ConnectionError(_))));

    let mut sse = HttpSseTransport::new(&format!("{origin_base}/mcp"), None);
    let (r3, ()) = tokio::join!(sse.start(), async {
        let (mut s, _) = accept_http_request(&origin).await;
        s.write_all(r307.as_bytes()).await.unwrap();
    });
    assert!(matches!(r3, Err(McpError::ConnectionError(_))));
    let ep_userinfo = url_with_userinfo(
        "http",
        "u",
        Some("p"),
        &format!("{}/msg", origin.local_addr().unwrap()),
    );
    assert!(matches!(
        sse.same_origin_endpoint(&ep_userinfo),
        Err(McpError::ConnectionError(_))
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(150), foreign.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn http_transport_and_sse_enforce_chunked_limit_and_timeout() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let mut http = HttpTransport::new(&url, None);
    http.max_message_bytes = Some(16);
    http.call_timeout = Duration::from_secs(5);
    let (exact, over) = (br#"{"ok":"1234567"}"#, br#"{"ok":"12345678"}"#);

    let serve = async {
        let (mut s1, _) = accept_http_request(&server).await;
        write_chunked_reply(&mut s1, "application/json", &[&exact[..8], &exact[8..]]).await;
        let (mut s2, _) = accept_http_request(&server).await;
        write_chunked_reply(&mut s2, "application/json", &[&over[..9], &over[9..]]).await;
        for resp in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{\"a\":"[..],
            &b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n"[..],
            &b""[..],
        ] {
            let (mut s, _) = accept_http_request(&server).await;
            tokio::spawn(async move {
                if !resp.is_empty() {
                    let _ = s.write_all(resp).await;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            });
        }
    };
    let run = async {
        http.send(json!({"id": 1})).await.unwrap();
        assert_eq!(http.receive().await.unwrap(), json!({"ok": "1234567"}));
        let over = http.send(json!({"id": 2})).await;
        assert!(matches!(over, Err(McpError::Protocol { code: -32600, .. })));
        http.call_timeout = Duration::from_millis(80);
        let body_err = http.send(json!({"id": 3})).await.unwrap_err();
        assert!(
            matches!(body_err, McpError::ConnectionError(m) if m.contains("response timed out"))
        );
        let mut sse = HttpSseTransport::new(&url, None);
        sse.sse_read_timeout = Duration::from_millis(80);
        let sse_err = sse.send(json!({"id": 4})).await.unwrap_err();
        assert!(
            matches!(sse_err, McpError::ConnectionError(m) if m.contains("response timed out"))
        );
        let head = http.send(json!({"id": 5})).await.unwrap_err();
        assert!(matches!(head, McpError::ConnectionError(m) if m.contains("request timed out")));
    };
    tokio::join!(serve, run);
}

#[tokio::test]
async fn oauth_rejects_invalid_urls_and_same_or_cross_origin_redirects_without_echoing() {
    for bad in [
        "http://auth.example.com/token".to_string(),
        url_with_userinfo("https", "u", Some("p"), "auth.example.com/token"),
        url_with_userinfo("http", "u", None, "127.0.0.1:9999/token"),
    ] {
        let cfg = OAuthConfig::new("cid", "csec", "about:blank", bad);
        assert!(matches!(cfg.get_token().await, Err(McpError::Config(_))));
    }

    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_base = format!("http://{}", origin.local_addr().unwrap());
    let foreign_loc = format!("http://{}/steal", foreign.local_addr().unwrap());
    let same_loc = format!("{origin_base}/moved");
    let cfg = OAuthConfig::new("cid", "csec", "about:blank", format!("{origin_base}/token"));

    for (status, loc) in [
        ("307 Temporary Redirect", foreign_loc.as_str()),
        ("308 Permanent Redirect", foreign_loc.as_str()),
        ("307 Temporary Redirect", same_loc.as_str()),
    ] {
        let reply = redirect_reply(status, loc, "SECRET_TOKEN_LEAK");
        let serve = async {
            let (mut s, _) = accept_http_request(&origin).await;
            s.write_all(reply.as_bytes()).await.unwrap();
        };
        let (res, ()) = tokio::join!(cfg.get_token(), serve);
        let err = res.unwrap_err();
        assert!(matches!(&err, McpError::Auth(m) if !m.contains("SECRET_TOKEN_LEAK")));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(150), foreign.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn oauth_enforces_64kib_chunked_exact_limit_and_plus_one() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_url = format!("http://{}/token", origin.local_addr().unwrap());
    let cfg = OAuthConfig::new("cid", "csec", "about:blank", token_url);
    let prefix = br#"{"access_token":""#;
    let suffix = br#""}"#;
    let exact_pad = vec![b'a'; OAUTH_TOKEN_MAX_BYTES - prefix.len() - suffix.len()];
    let over_pad = vec![b'a'; OAUTH_TOKEN_MAX_BYTES - prefix.len() - suffix.len() + 1];
    let expected = String::from_utf8(exact_pad.clone()).unwrap();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();

    let serve = async {
        let (mut s1, _) = accept_http_request(&origin).await;
        write_chunked_reply(&mut s1, "application/json", &[prefix, &exact_pad, suffix]).await;
        let (mut s2, _) = accept_http_request(&origin).await;
        write_chunked_reply(&mut s2, "application/json", &[prefix, &over_pad, suffix]).await;
    };
    let run = async {
        let ok = cfg
            .fetch_token_with_limits(&client, Duration::from_secs(5), OAUTH_TOKEN_MAX_BYTES)
            .await
            .unwrap();
        assert_eq!(ok, expected);
        let over = cfg
            .fetch_token_with_limits(&client, Duration::from_secs(5), OAUTH_TOKEN_MAX_BYTES)
            .await
            .unwrap_err();
        assert!(matches!(&over, McpError::Auth(m) if m.contains("65536") && !m.contains("aaaa")));
    };
    tokio::join!(serve, run);
}

#[tokio::test]
async fn oauth_handles_truncated_and_stalled_responses_without_echo() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_url = format!("http://{}/token", origin.local_addr().unwrap());
    let cfg = OAuthConfig::new("cid", "csec", "about:blank", token_url);
    let client = build_pinned_resource_client(None, RESOURCE_CONNECT_TIMEOUT);

    let serve = async {
        for (reply, sleep_ms) in [
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\nshort"
                    .as_slice(),
                0u64,
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{".as_slice(),
                250,
            ),
            (b"".as_slice(), 0),
            (b"".as_slice(), 250),
        ] {
            let (mut s, _) = accept_http_request(&origin).await;
            if !reply.is_empty() {
                s.write_all(reply).await.unwrap();
            }
            if sleep_ms > 0 {
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
        }
    };
    let run = async {
        for (ms, must_have) in [
            (5000u64, ""),
            (80, "timed out"),
            (5000, "Token request failed"),
            (80, "timed out"),
        ] {
            let err = cfg
                .fetch_token_with_limits(&client, Duration::from_millis(ms), OAUTH_TOKEN_MAX_BYTES)
                .await
                .unwrap_err();
            assert!(
                matches!(&err, McpError::Auth(m) if m.contains(must_have) && !m.contains("short"))
            );
        }
    };
    tokio::join!(serve, run);
}

#[tokio::test]
async fn dynamic_resource_rejects_dropped_and_stalled_headers() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/edge", server.local_addr().unwrap());
    let client = build_pinned_resource_client(None, RESOURCE_CONNECT_TIMEOUT);
    let resource = ResourceInfo {
        uri: uri.clone(),
        name: "res".into(),
        description: None,
        mime_type: Some("text/plain".into()),
    };

    let serve = async {
        let (s1, _) = accept_http_request(&server).await;
        drop(s1);
        let (_s2, _) = accept_http_request(&server).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let fetch = async {
        let url = reqwest::Url::parse(&uri).unwrap();
        for ms in [5000u64, 80] {
            let limits = ResourceReadLimits {
                deadline: tokio::time::Instant::now() + Duration::from_millis(ms),
                max_bytes: 64,
            };
            let err = fetch_bounded_resource_response(&client, url.clone(), &resource, limits)
                .await
                .unwrap_err();
            assert!(matches!(err, McpError::ConnectionError(_)));
        }
    };
    tokio::join!(serve, fetch);
}
