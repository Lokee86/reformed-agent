use super::*;
use crate::tools::url_safety::dns_resolver::DEFAULT_CONNECT_TIMEOUT;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, HeaderValue};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub(super) fn test_opts(timeout: Duration, max_bytes: u64) -> CheckedGetOptions {
    let mut opts = CheckedGetOptions::new(timeout, max_bytes);
    opts.enforce_website_policy = false;
    opts
}

pub(super) struct StaticAddrResolver(pub(super) SocketAddr);
impl Resolve for StaticAddrResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        let addr = self.0;
        Box::pin(async move {
            let addrs: Addrs = Box::new(std::iter::once(addr));
            Ok(addrs)
        })
    }
}

pub(super) fn client_for(addr: SocketAddr) -> SafeFetchClient {
    SafeFetchClient::with_test_resolver(
        CheckedFetchPolicy::StrictPublic,
        Arc::new(StaticAddrResolver(addr)),
        DEFAULT_CONNECT_TIMEOUT,
    )
    .unwrap()
}

pub(super) async fn spawn_http_sequence(
    responses: Vec<Vec<u8>>,
) -> (
    SocketAddr,
    Arc<tokio::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let seen_ref = Arc::clone(&seen);
    let handle = tokio::spawn(async move {
        for raw in responses {
            let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut buf = [0u8; 2048];
            let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(0);
            seen_ref
                .lock()
                .await
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = sock.write_all(&raw).await;
            let _ = sock.shutdown().await;
        }
    });
    (addr, seen, handle)
}

#[test]
fn validate_checked_url_blocks_raw_authority_and_schemes() {
    let strict = SafeFetchClient::strict(DEFAULT_CONNECT_TIMEOUT).unwrap();
    let opts = test_opts(Duration::from_secs(5), 1024);
    assert_eq!(opts, opts);
    assert!(!format!("{opts:?}").is_empty());
    let cred = ["http://", "alice", ":", "pw", "@93.184.216.34/secret?k=v"].concat();
    for raw in [
        "",
        " https://93.184.216.34/a",
        "https://93.184.216.34/a ",
        "https://93.184.216.34/a\r\n",
        "javascript:alert(1)",
        "ftp://93.184.216.34/a",
        "http:93.184.216.34/a",
        "http://93.184.216.34:/a",
        "http://93.184.216.34:0/a",
        "http://93.184.216.34:080/a",
        "http://93.184.216.34:+80/a",
        "http://93.184.216.34:99999/a",
        "http://[::1",
        "http://[::1]:0/a",
        cred.as_str(),
    ] {
        let msg = validate_checked_url(&strict, raw, opts)
            .unwrap_err()
            .to_string();
        assert!(msg.starts_with("Blocked:") && !msg.contains("secret") && !msg.contains("alice"));
    }
}

const BLOCKED_STRICT_URLS: &[&str] = &[
    "http://metadata.google.internal./latest",
    "http://127.0.0.1/a",
    "http://169.254.169.254/latest",
    "http://168.63.129.16/machine",
    "http://192.0.0.1/ietf",
    "http://192.0.2.1/doc",
    "http://198.51.100.1/doc",
    "http://203.0.113.1/doc",
    "http://192.88.99.1/relay",
    "http://240.0.0.1/reserved",
    "http://[2001:2::1]/bench",
    "http://[2001:5::1]/ietf",
    "http://[2001:1ff::1]/ietf",
    "http://[2001:db8::1]/doc",
    "http://[3fff::1]/doc",
    "http://[5f00::1]/srv6",
    "http://[4000::1]/reserved",
    "http://[fd20:ce::254]/computeMetadata/v1/",
    "http://[fd00:ec2::23]/v1/credentials",
    "http://[::ffff:93.184.216.34]/mapped",
    "http://[64:ff9b::7f00:1]/a",
    "http://[64:ff9b::a83f:8110]/a",
    "http://[64:ff9b::c633:6401]/doc",
    "http://[2002:c0a8:101::1]/a",
    "http://[2002:c000:0001::1]/ietf",
    "http://[2002:c000:0201::1]/doc",
    "http://[2002:a83f:8110::1]/wire",
    "http://[2001:0::1]/a",
];

#[test]
fn validate_checked_url_blocks_metadata_cloud_and_non_public_ips() {
    let strict = SafeFetchClient::strict(DEFAULT_CONNECT_TIMEOUT).unwrap();
    let opts = test_opts(Duration::from_secs(5), 1024);
    for raw in BLOCKED_STRICT_URLS {
        let msg = validate_checked_url(&strict, raw, opts)
            .unwrap_err()
            .to_string();
        assert!(msg.starts_with("Blocked:") && !msg.contains("169.254"));
    }
    assert!(validate_checked_url(&strict, "https://93.184.216.34:443/ok", opts).is_ok());
    assert!(validate_checked_url(&strict, "https://[2606:4700:4700::1111]:443/ok", opts).is_ok());
    assert!(validate_checked_url(&strict, "https://[2002:5db8:d822::1]:443/ok", opts).is_ok());
}

#[test]
fn website_policy_blocks_initial_redirect_and_unreadable_yaml() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.yaml");
    std::fs::write(
        &cfg,
        "security:\n  website_blocklist:\n    enabled: true\n    domains:\n      - blocked.example.test\n",
    )
    .unwrap();
    let _home = crate::tools::url_safety::tests::EnvVarGuard::set(
        "HERMES_HOME",
        dir.path().to_str().unwrap(),
    );
    let strict = SafeFetchClient::strict(DEFAULT_CONNECT_TIMEOUT).unwrap();
    let opts = CheckedGetOptions::new(Duration::from_secs(5), 1024);
    let cur = Url::parse("https://ok.example.test/start").unwrap();
    assert!(validate_checked_url(&strict, "https://ok.example.test/", opts).is_ok());
    assert_eq!(
        validate_checked_url(&strict, "https://blocked.example.test/x", opts),
        Err(CheckedFetchError::Blocked(
            "URL matches website access policy"
        ))
    );
    assert_eq!(
        resolve_redirect_hop(
            CheckedFetchPolicy::StrictPublic,
            &cur,
            &header_loc("https://blocked.example.test/x"),
            opts
        ),
        Err(CheckedFetchError::Blocked(
            "redirect target matches website access policy"
        ))
    );
    std::fs::write(&cfg, "security: [unclosed").unwrap();
    assert_eq!(
        validate_checked_url(&strict, "https://ok.example.test/", opts),
        Err(CheckedFetchError::Blocked(
            "website policy could not be read"
        ))
    );
}

#[test]
fn resolve_redirect_hop_validates_location_cardinality_and_encoding() {
    let opts = test_opts(Duration::from_secs(5), 1024);
    let policy = CheckedFetchPolicy::StrictPublic;
    let cur = Url::parse("https://fetch.example.test/start").unwrap();

    assert_eq!(
        resolve_redirect_hop(policy, &cur, &HeaderMap::new(), opts),
        Err(CheckedFetchError::InvalidRedirect(
            "missing Location header"
        ))
    );
    let mut dup = HeaderMap::new();
    dup.append(LOCATION, HeaderValue::from_static("/a"));
    dup.append(LOCATION, HeaderValue::from_static("/b"));
    assert_eq!(
        resolve_redirect_hop(policy, &cur, &dup, opts),
        Err(CheckedFetchError::InvalidRedirect(
            "multiple Location headers"
        ))
    );
    let mut bad_utf8 = HeaderMap::new();
    bad_utf8.insert(LOCATION, HeaderValue::from_bytes(b"/\xff").unwrap());
    assert_eq!(
        resolve_redirect_hop(policy, &cur, &bad_utf8, opts),
        Err(CheckedFetchError::InvalidRedirect(
            "non-UTF-8 Location header"
        ))
    );
}

fn header_loc(val: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(LOCATION, HeaderValue::from_str(val).unwrap());
    h
}

#[test]
fn resolve_redirect_hop_blocks_unsafe_authority_malformed_and_downgrade() {
    let opts = test_opts(Duration::from_secs(5), 1024);
    let policy = CheckedFetchPolicy::StrictPublic;
    let cur = Url::parse("https://fetch.example.test/start").unwrap();
    let cred_loc = ["//", "user", ":", "pw", "@93.184.216.34/x"].concat();
    for bad in [
        "",
        " /a",
        "\\\\evil.test/x",
        "/\\evil.test/x",
        "//93.184.216.34:0/x",
        "http://93.184.216.34:/x",
        cred_loc.as_str(),
    ] {
        let err = resolve_redirect_hop(policy, &cur, &header_loc(bad), opts).unwrap_err();
        assert_eq!(
            err,
            CheckedFetchError::InvalidRedirect("unsafe redirect authority")
        );
        assert!(!err.to_string().contains("evil.test"));
    }
    assert_eq!(
        resolve_redirect_hop(policy, &cur, &header_loc("http://[::1"), opts),
        Err(CheckedFetchError::InvalidRedirect(
            "malformed Location header"
        ))
    );
    assert_eq!(
        resolve_redirect_hop(
            policy,
            &cur,
            &header_loc("http://fetch.example.test/plain"),
            opts
        ),
        Err(CheckedFetchError::Blocked(
            "redirect protocol downgrade is not allowed"
        ))
    );
    for rel in ["/next/path", "/next/item:1"] {
        assert_eq!(
            resolve_redirect_hop(policy, &cur, &header_loc(rel), opts)
                .unwrap()
                .as_str(),
            format!("https://fetch.example.test{rel}")
        );
    }
}

#[tokio::test]
async fn five_redirects_succeed_without_referer() {
    let mut resps: Vec<Vec<u8>> = [301, 302, 303, 307, 308]
        .iter()
        .enumerate()
        .map(|(i, code)| {
            format!(
                "HTTP/1.1 {code} Move\r\nLocation: /hop{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                i + 1
            )
            .into_bytes()
        })
        .collect();
    resps.push(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone"
            .to_vec(),
    );
    let (addr, seen, srv) = spawn_http_sequence(resps).await;
    let opts = test_opts(Duration::from_secs(5), 4);
    let url = format!("http://fetch.example.test:{}/hop0", addr.port());
    let (body, ct) = checked_get_bytes(&client_for(addr), &url, opts)
        .await
        .unwrap();
    assert_eq!(body, b"done");
    assert_eq!(ct.as_deref(), Some("text/plain"));
    assert!(seen
        .lock()
        .await
        .iter()
        .all(|req| !req.to_ascii_lowercase().contains("referer:")));
    srv.await.unwrap();
}

#[tokio::test]
async fn sixth_redirect_clamps_high_limit_and_rejects_non_redirect_3xx() {
    let mut opts = test_opts(Duration::from_secs(5), 64);
    opts.max_redirects = 20;
    let six: Vec<Vec<u8>> = (0..6)
        .map(|i| {
            format!(
                "HTTP/1.1 302 Move\r\nLocation: /h{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                i + 1
            )
            .into_bytes()
        })
        .collect();
    let (addr, seen, srv) = spawn_http_sequence(six).await;
    let err = checked_get(
        &client_for(addr),
        &format!("http://fetch.example.test:{}/h0", addr.port()),
        opts,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err, CheckedFetchError::TooManyRedirects);
    srv.await.unwrap();
    assert_eq!(seen.lock().await.len(), 6);

    let (addr2, _, srv2) = spawn_http_sequence(vec![
        b"HTTP/1.1 300 Multiple Choices\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_vec(),
    ])
    .await;
    let err2 = checked_get(
        &client_for(addr2),
        &format!("http://fetch.example.test:{}/c", addr2.port()),
        opts,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        err2,
        CheckedFetchError::HttpStatus(StatusCode::MULTIPLE_CHOICES)
    );
    srv2.await.unwrap();
}
