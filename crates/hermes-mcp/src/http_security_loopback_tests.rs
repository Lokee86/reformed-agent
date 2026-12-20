use std::time::Duration;

use reqwest::Url;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::{is_loopback_host, validate_configured_http_url, ConfiguredHttpClient};
use crate::McpError;

#[test]
fn loopback_host_is_exact_and_strict_on_brackets_and_dots() {
    for allowed in [
        "localhost",
        "127.0.0.1",
        "127.0.0.2",
        "127.255.255.254",
        "::1",
        "[::1]",
    ] {
        assert!(is_loopback_host(allowed), "expected loopback for {allowed}");
    }

    // `Url` lowercases domain hosts, so callers never pass upper case.
    for rejected in [
        "",
        "LOCALHOST",
        "localhost.",
        "sub.localhost",
        "[127.0.0.1]",
        "[::1",
        "::1]",
        "[[::1]]",
        "0.0.0.0",
        "::",
        "::ffff:127.0.0.1",
        "169.254.169.254",
        "mcp.example.com",
    ] {
        assert!(
            !is_loopback_host(rejected),
            "expected non-loopback for {rejected}"
        );
    }
}

#[test]
fn configured_http_client_routes_https_loopback_hosts_to_loopback_client() {
    let clients = ConfiguredHttpClient::new(Duration::from_secs(5));

    for raw in [
        "http://localhost:8080/mcp",
        "http://127.0.0.1:8080/mcp",
        "https://localhost:8443/mcp",
        "https://LOCALHOST:8443/mcp",
        "https://127.0.0.1:8443/mcp",
        "https://127.0.0.2:8443/mcp",
        "https://[::1]:8443/mcp",
    ] {
        let url = Url::parse(raw).expect("valid test URL");
        assert!(
            std::ptr::eq(clients.for_url(&url), &clients.loopback),
            "{raw} must select loopback no-proxy client"
        );
    }

    for raw in [
        "https://mcp.example.com/api",
        "https://sub.localhost/api",
        "https://localhost.:8443/mcp",
        "https://93.184.216.34/api",
    ] {
        let url = Url::parse(raw).expect("valid test URL");
        assert!(
            std::ptr::eq(clients.for_url(&url), &clients.https),
            "{raw} must select standard HTTPS client"
        );
    }

    assert!(matches!(
        validate_configured_http_url("http://localhost./mcp", "test"),
        Err(McpError::Config(_))
    ));
    assert!(validate_configured_http_url("https://localhost./mcp", "test").is_ok());
}

#[tokio::test]
async fn configured_loopback_client_pins_localhost_and_omits_referer() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let port = listener.local_addr().expect("listener addr").port();
    let clients = ConfiguredHttpClient::new(Duration::from_secs(5));

    let url = Url::parse(&format!("http://localhost:{port}/mcp")).expect("loopback URL");
    let serve = async {
        let (stream, _) = listener.accept().await.expect("accept connection");
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await.expect("read header line");
            if n == 0 || line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let mut stream = reader.into_inner();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .expect("write response");
        head.to_ascii_lowercase()
    };

    let (resp, head) = tokio::join!(clients.for_url(&url).get(url.clone()).send(), serve);
    let resp = resp.expect("loopback request succeeds");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert!(!head.contains("referer:"), "unexpected referer: {head}");
}
