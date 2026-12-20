use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::Instant;

use crate::client::ResourceInfo;
use crate::http_security::{
    build_pinned_resource_client, is_public_ip, prepare_public_resource_client,
    resolve_public_addrs, system_lookup_host, validate_configured_http_url,
    validate_public_https_url, vet_public_socket_addrs, PublicTarget, ResourceFetchConfig,
    ResourceReadLimits, DEFAULT_RESOURCE_FETCH_CONFIG, RESOURCE_CONNECT_TIMEOUT,
    RESOURCE_MAX_BYTES,
};
use crate::server::{fetch_bounded_resource_response, fetch_dynamic_web_resource, McpServer};
use crate::McpError;
use hermes_tools::ToolRegistry;

const NON_PUBLIC_IPS: &[&str] = &[
    "0.0.0.0",
    "10.0.0.1",
    "100.64.0.1",
    "100.100.100.200",
    "127.0.0.1",
    "169.254.169.254",
    "172.16.0.1",
    "192.0.0.1",
    "192.0.2.1",
    "192.88.99.1",
    "192.168.1.1",
    "198.18.0.1",
    "198.51.100.1",
    "203.0.113.1",
    "224.0.0.1",
    "240.0.0.1",
    "255.255.255.255",
    "::",
    "::1",
    "::127.0.0.1",
    "::ffff:127.0.0.1",
    "::ffff:169.254.169.254",
    "::ffff:10.0.0.1",
    "64:ff9b::127.0.0.1",
    "64:ff9b:1::1",
    "100::1",
    "fc00::1",
    "fd00:ec2::254",
    "fe80::1",
    "ff02::1",
    "2001::1",
    "2001:2::1",
    "2001:db8::1",
    "2002:7f00:1::1",
    "3fff::1",
];

const PUBLIC_IPS: &[&str] = &[
    "1.1.1.1",
    "93.184.216.34",
    "::ffff:93.184.216.34",
    "2606:2800:220:1:248:1893:25c8:1946",
];

pub(crate) fn mk_resource(uri: &str) -> ResourceInfo {
    ResourceInfo {
        uri: uri.to_string(),
        name: "res".into(),
        description: None,
        mime_type: Some("text/plain".into()),
    }
}

pub(crate) fn redirect_reply(status: &str, location: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub(crate) async fn read_request_head(listener: &TcpListener) -> (tokio::net::TcpStream, String) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await.unwrap();
        if n == 0 || line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    (reader.into_inner(), head)
}

pub(crate) async fn write_chunked_reply(
    stream: &mut tokio::net::TcpStream,
    content_type: &str,
    chunks: &[&[u8]],
) {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes()).await.unwrap();
    for chunk in chunks {
        let prefix = format!("{:x}\r\n", chunk.len());
        stream.write_all(prefix.as_bytes()).await.unwrap();
        stream.write_all(chunk).await.unwrap();
        stream.write_all(b"\r\n").await.unwrap();
    }
    stream.write_all(b"0\r\n\r\n").await.unwrap();
}

pub(crate) fn url_with_userinfo(
    scheme: &str,
    user: &str,
    pass: Option<&str>,
    rest: &str,
) -> String {
    let mut url = String::from(scheme);
    url.push_str("://");
    url.push_str(user);
    if let Some(secret) = pass {
        url.push(':');
        url.push_str(secret);
    }
    url.push('@');
    url.push_str(rest);
    url
}

#[test]
fn configured_http_url_policy_accepts_https_and_loopback_and_rejects_userinfo_or_plaintext() {
    for valid in [
        "https://mcp.example.com/api",
        "https://127.0.0.1:8443/mcp",
        "http://localhost:8080/mcp",
        "http://LOCALHOST/mcp",
        "http://127.0.0.1:8080/mcp",
        "http://127.0.0.2/mcp",
        "http://[::1]:8080/mcp",
        "https://mcp.example.com/path?email=a@b.com",
    ] {
        assert!(
            validate_configured_http_url(valid, "test").is_ok(),
            "{valid}"
        );
    }
    for invalid in [
        "http://[".to_string(),
        "about:blank".to_string(),
        "ftp://mcp.example.com/api".to_string(),
        "file:///etc/passwd".to_string(),
        "http://mcp.example.com/api".to_string(),
        "http://169.254.169.254/latest".to_string(),
        "http://0.0.0.0:8080/mcp".to_string(),
        "http://sub.localhost/mcp".to_string(),
        "http://localhost./mcp".to_string(),
        url_with_userinfo("https", "user", Some("pass"), "mcp.example.com/api"),
        url_with_userinfo("https", "user", None, "mcp.example.com/api"),
        url_with_userinfo("https", "", Some("pass"), "mcp.example.com/api"),
        url_with_userinfo("https", "", None, "mcp.example.com/api"),
        url_with_userinfo("http", "user", Some("pass"), "127.0.0.1:8080/mcp"),
        url_with_userinfo("http", "", None, "localhost:8080/mcp"),
    ] {
        assert!(
            matches!(
                validate_configured_http_url(&invalid, "test"),
                Err(McpError::Config(_))
            ),
            "{invalid}"
        );
    }
}

#[test]
fn public_ip_classifier_rejects_all_non_public_v4_and_v6_ranges() {
    for blocked in NON_PUBLIC_IPS {
        let ip: IpAddr = blocked.parse().unwrap();
        assert!(!is_public_ip(ip), "must reject non-public IP {blocked}");
    }
    for allowed in PUBLIC_IPS {
        let ip: IpAddr = allowed.parse().unwrap();
        assert!(is_public_ip(ip), "must allow public IP {allowed}");
    }
}

#[test]
fn public_https_url_validation_rejects_literals_metadata_and_userinfo() {
    for bad in [
        "https://[".to_string(),
        "http://93.184.216.34/doc".to_string(),
        "HTTP://93.184.216.34/doc".to_string(),
        url_with_userinfo("https", "user", Some("pass"), "93.184.216.34/doc"),
        url_with_userinfo("https", "", None, "example.com/doc"),
        "https://127.0.0.1/doc".to_string(),
        "https://[::1]/doc".to_string(),
        "https://[::ffff:127.0.0.1]/doc".to_string(),
        "https://2130706433/doc".to_string(),
        "https://169.254.169.254/latest/meta-data/".to_string(),
        "https://[fd00:ec2::254]/latest/meta-data/".to_string(),
        "https://localhost/doc".to_string(),
        "https://sub.localhost/doc".to_string(),
        "https://host.local/doc".to_string(),
        "https://metadata.google.internal/computeMetadata/v1/".to_string(),
        "https://metadata.goog/computeMetadata/v1/".to_string(),
    ] {
        assert!(
            matches!(validate_public_https_url(&bad), Err(McpError::Forbidden(_))),
            "{bad}"
        );
    }
    let (_, ip_target) = validate_public_https_url("https://93.184.216.34:8443/doc").unwrap();
    assert_eq!(
        ip_target,
        PublicTarget::Ip("93.184.216.34:8443".parse().unwrap())
    );
    let (_, dom_target) = validate_public_https_url("https://Public.Example/doc").unwrap();
    assert_eq!(
        dom_target,
        PublicTarget::Domain {
            host: "public.example".into(),
            port: 443,
        }
    );
}

#[tokio::test]
async fn dns_vetting_rejects_empty_mixed_and_lookup_errors() {
    let deadline = Instant::now() + Duration::from_secs(5);
    assert!(matches!(
        vet_public_socket_addrs(vec![]),
        Err(McpError::Forbidden(_))
    ));
    for mixed in [
        vec!["93.184.216.34:443", "127.0.0.1:443"],
        vec!["93.184.216.34:443", "169.254.169.254:443"],
        vec![
            "[2606:2800:220:1:248:1893:25c8:1946]:443",
            "[::ffff:10.0.0.1]:443",
        ],
    ] {
        let parsed: Vec<SocketAddr> = mixed.into_iter().map(|s| s.parse().unwrap()).collect();
        assert!(matches!(
            vet_public_socket_addrs(parsed),
            Err(McpError::Forbidden(_))
        ));
    }
    let err = resolve_public_addrs("dns-fail.example", 443, deadline, |_, _| async {
        Err(std::io::Error::other("nxdomain"))
    })
    .await;
    assert!(matches!(err, Err(McpError::ConnectionError(_))));
}

#[tokio::test]
async fn dns_vetting_enforces_timeouts_and_prepares_pinned_clients() {
    let timed_out = resolve_public_addrs(
        "dns-slow.example",
        443,
        Instant::now() + Duration::from_millis(20),
        |_, _| async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(vec!["93.184.216.34:443".parse().unwrap()])
        },
    )
    .await;
    assert!(matches!(timed_out, Err(McpError::ConnectionError(_))));

    let expired = resolve_public_addrs("expired.example", 443, Instant::now(), |_, _| async {
        Ok(vec!["93.184.216.34:443".parse().unwrap()])
    })
    .await;
    assert!(matches!(expired, Err(McpError::ConnectionError(_))));

    let local_lookup = system_lookup_host("127.0.0.1".into(), 443).await.unwrap();
    assert!(!local_lookup.is_empty());

    let prepared = prepare_public_resource_client(
        "https://public.example/doc",
        DEFAULT_RESOURCE_FETCH_CONFIG,
        Instant::now() + Duration::from_secs(5),
        |_, _| async { Ok(vec!["93.184.216.34:443".parse().unwrap()]) },
    )
    .await;
    assert!(prepared.is_ok());
}

#[tokio::test(start_paused = true)]
async fn dynamic_web_resource_expired_deadline_stops_before_connecting() {
    let resource = mk_resource("https://93.184.216.34/doc");
    let zero_cfg = ResourceFetchConfig {
        connect_timeout: Duration::from_secs(5),
        total_timeout: Duration::ZERO,
        max_bytes: RESOURCE_MAX_BYTES,
    };
    let err = fetch_dynamic_web_resource(&resource, zero_cfg, |_, _| async { Ok(vec![]) })
        .await
        .unwrap_err();
    assert!(matches!(err, McpError::ConnectionError(_)), "{err:?}");
}

#[tokio::test]
async fn dynamic_resource_rejects_307_308_redirects_with_zero_destination_hits() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_url = format!("http://{}/doc", origin.local_addr().unwrap());
    let foreign_url = format!("http://{}/steal", foreign.local_addr().unwrap());
    let client = build_pinned_resource_client(None, RESOURCE_CONNECT_TIMEOUT);
    let resource = mk_resource(&origin_url);
    for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
        let reply = redirect_reply(status, &foreign_url, "");
        let serve = async {
            let (mut stream, _) = read_request_head(&origin).await;
            stream.write_all(reply.as_bytes()).await.unwrap();
        };
        let limits = ResourceReadLimits {
            deadline: Instant::now() + Duration::from_secs(5),
            max_bytes: RESOURCE_MAX_BYTES,
        };
        let (res, ()) = tokio::join!(
            fetch_bounded_resource_response(
                &client,
                reqwest::Url::parse(&origin_url).unwrap(),
                &resource,
                limits
            ),
            serve
        );
        assert!(matches!(
            res,
            Err(McpError::Protocol {
                code: 307 | 308,
                ..
            })
        ));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(150), foreign.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn dynamic_resource_enforces_one_mib_chunked_exact_limit_and_plus_one() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/chunked", server.local_addr().unwrap());
    let client = build_pinned_resource_client(None, RESOURCE_CONNECT_TIMEOUT);
    let resource = mk_resource(&uri);
    let half = vec![b'x'; RESOURCE_MAX_BYTES / 2];
    let half_plus_one = vec![b'x'; RESOURCE_MAX_BYTES / 2 + 1];

    let serve = async {
        let (mut s1, _) = read_request_head(&server).await;
        write_chunked_reply(&mut s1, "text/plain", &[&half, &half]).await;
        let (mut s2, _) = read_request_head(&server).await;
        write_chunked_reply(&mut s2, "text/plain", &[&half, &half_plus_one]).await;
    };
    let fetch = async {
        let limits = ResourceReadLimits {
            deadline: Instant::now() + Duration::from_secs(10),
            max_bytes: RESOURCE_MAX_BYTES,
        };
        let ok = fetch_bounded_resource_response(
            &client,
            reqwest::Url::parse(&uri).unwrap(),
            &resource,
            limits,
        )
        .await
        .unwrap();
        assert_eq!(ok[0]["text"].as_str().unwrap().len(), RESOURCE_MAX_BYTES);

        let over = fetch_bounded_resource_response(
            &client,
            reqwest::Url::parse(&uri).unwrap(),
            &resource,
            limits,
        )
        .await
        .unwrap_err();
        assert!(matches!(over, McpError::Protocol { code: -32600, .. }));
    };
    tokio::join!(serve, fetch);
}

#[tokio::test]
async fn dynamic_resource_rejects_invalid_utf8_and_body_timeout() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/edge", server.local_addr().unwrap());
    let client = build_pinned_resource_client(None, RESOURCE_CONNECT_TIMEOUT);
    let resource = mk_resource(&uri);

    let serve = async {
        let (mut s1, _) = read_request_head(&server).await;
        write_chunked_reply(&mut s1, "text/plain", &[b"\xff\xfe"]).await;
        let (mut s2, _) = read_request_head(&server).await;
        s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\npart")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let fetch = async {
        let url = reqwest::Url::parse(&uri).unwrap();
        let mk = |d| ResourceReadLimits {
            deadline: Instant::now() + d,
            max_bytes: 64,
        };
        let bad_utf8 = fetch_bounded_resource_response(
            &client,
            url.clone(),
            &resource,
            mk(Duration::from_secs(5)),
        )
        .await
        .unwrap_err();
        assert!(matches!(bad_utf8, McpError::Protocol { code: -32603, .. }));
        let body_timeout =
            fetch_bounded_resource_response(&client, url, &resource, mk(Duration::from_millis(80)))
                .await
                .unwrap_err();
        assert!(matches!(body_timeout, McpError::ConnectionError(_)));
    };
    tokio::join!(serve, fetch);
}

#[tokio::test]
async fn mcp_server_rejects_imds_dynamic_resource() {
    let mut mcp = McpServer::new(Arc::new(ToolRegistry::new()));
    let imds = "https://169.254.169.254/latest/meta-data/";
    mcp.add_resource(mk_resource(imds));
    let err = mcp
        .handle_request("resources/read", json!({"uri": imds}))
        .await
        .unwrap_err();
    assert!(matches!(err, McpError::Forbidden(_)));
}
