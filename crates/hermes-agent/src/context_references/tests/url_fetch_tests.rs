use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::context_references::url_fetch::{
    advance_body_len, fetch_url_bytes, verify_complete_body, PublicOnlyDnsResolver, UrlFetchClient,
    UrlFetchOptions, DEFAULT_CONNECT_TIMEOUT, MAX_REDIRECTS,
};
use crate::context_references::url_policy::{UrlFetchError, BLOCKED_REDIRECT_MSG, BLOCKED_URL_MSG};

pub(in crate::context_references) struct FixedHostResolver {
    target: SocketAddr,
}

impl Resolve for FixedHostResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        let target = self.target;
        Box::pin(async move {
            let addrs: Addrs = Box::new(std::iter::once(target));
            Ok(addrs)
        })
    }
}

pub(in crate::context_references) fn client_for(addr: SocketAddr) -> UrlFetchClient {
    UrlFetchClient::with_test_resolver(
        Arc::new(FixedHostResolver { target: addr }),
        DEFAULT_CONNECT_TIMEOUT,
    )
    .unwrap()
}

pub(in crate::context_references) async fn spawn_http_sequence(
    responses: Vec<Vec<u8>>,
) -> (
    SocketAddr,
    Arc<tokio::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let seen_task = Arc::clone(&seen);
    let handle = tokio::spawn(async move {
        for raw in responses {
            let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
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
            seen_task
                .lock()
                .await
                .push(String::from_utf8_lossy(&req).into_owned());
            let _ = sock.write_all(&raw).await;
            let _ = sock.shutdown().await;
        }
    });
    (addr, seen, handle)
}

#[tokio::test]
async fn dns_resolver_rejects_empty_error_metadata_and_loopback() {
    let default_resolver = PublicOnlyDnsResolver::new();
    assert!(format!("{default_resolver:?}").contains("PublicOnlyDnsResolver"));
    let loopback_err = default_resolver
        .resolve_host("127.0.0.1")
        .await
        .unwrap_err();
    assert!(loopback_err.to_string().contains("blocked DNS"));
    assert!(format!("{loopback_err:?}").contains("BlockedDnsError"));
    assert!(default_resolver
        .resolve_host("metadata.goog")
        .await
        .is_err());

    let err_resolver =
        PublicOnlyDnsResolver::with_lookup(|_| async { Err(io::Error::other("dns failure")) });
    assert!(err_resolver.resolve_host("example.com").await.is_err());

    let empty_resolver = PublicOnlyDnsResolver::with_lookup(|_| async { Ok(Vec::new()) });
    assert!(empty_resolver.resolve_host("example.com").await.is_err());

    let client = UrlFetchClient::new(DEFAULT_CONNECT_TIMEOUT).unwrap();
    assert!(format!("{client:?}").contains("UrlFetchClient"));
}

#[tokio::test]
async fn dns_resolver_rejects_mixed_answers_and_accepts_pure_public() {
    let bad_ips = [
        "127.0.0.1",
        "168.63.129.16",
        "192.0.2.1",
        "198.51.100.1",
        "203.0.113.1",
        "198.18.0.1",
        "fd00:ec2::254",
        "2001:5::1",
        "2001:1ff::1",
        "2001:db8::1",
        "3fff::1",
        "5f00::1",
        "4000::1",
    ];
    for raw in bad_ips {
        let bad: IpAddr = raw.parse().unwrap();
        let pub_ip: IpAddr = "93.184.216.34".parse().unwrap();
        let resolver = PublicOnlyDnsResolver::with_lookup(move |_| async move {
            Ok(vec![SocketAddr::new(pub_ip, 0), SocketAddr::new(bad, 0)])
        });
        assert!(resolver
            .resolve_host("multimedia.nt.qq.com.cn")
            .await
            .is_err());
    }

    let ok_resolver = PublicOnlyDnsResolver::with_lookup(|_| async {
        Ok(vec![
            SocketAddr::from(([93, 184, 216, 34], 0)),
            SocketAddr::new("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap(), 0),
        ])
    });
    assert_eq!(
        ok_resolver.resolve_host("example.com").await.unwrap().len(),
        2
    );
}

struct PublicResolveOkBridge(PublicOnlyDnsResolver, SocketAddr);

impl Resolve for PublicResolveOkBridge {
    fn resolve(&self, name: Name) -> Resolving {
        let fut = self.0.resolve(name);
        let local = self.1;
        Box::pin(async move {
            let mut addrs = fut.await?;
            assert_eq!(addrs.next().unwrap().ip(), IpAddr::from([93, 184, 216, 34]));
            Ok(Box::new(std::iter::once(local)) as Addrs)
        })
    }
}

#[tokio::test]
async fn resolve_trait_returns_vetted_public_addrs() {
    let (addr, _, srv) = spawn_http_sequence(vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
    ])
    .await;
    let inner = PublicOnlyDnsResolver::with_lookup(|_| async {
        Ok(vec![SocketAddr::from(([93, 184, 216, 34], 0))])
    });
    let client = UrlFetchClient::with_test_resolver(
        Arc::new(PublicResolveOkBridge(inner, addr)),
        DEFAULT_CONNECT_TIMEOUT,
    )
    .unwrap();
    let body = fetch_url_bytes(
        &client,
        &format!("http://public.example.test:{}/ok", addr.port()),
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(body, b"ok");
    srv.await.unwrap();
}

#[tokio::test]
async fn five_redirects_succeed_preserving_host_without_referer() {
    let mut five_hops: Vec<Vec<u8>> = (1..=MAX_REDIRECTS)
        .map(|step| {
            format!("HTTP/1.1 302 Found\r\nLocation: /step{step}\r\nConnection: close\r\n\r\n")
                .into_bytes()
        })
        .collect();
    five_hops
        .push(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone".to_vec());
    let (a1, seen1, s1) = spawn_http_sequence(five_hops).await;
    let body = fetch_url_bytes(
        &client_for(a1),
        &format!("http://fetch.example.test:{}/start", a1.port()),
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(body, b"done");
    s1.await.unwrap();
    let reqs = seen1.lock().await;
    assert_eq!(reqs.len(), MAX_REDIRECTS + 1);
    let expected_host = format!("host: fetch.example.test:{}", a1.port());
    for req in reqs.iter() {
        let lower = req.to_ascii_lowercase();
        assert!(lower.contains(&expected_host));
        assert!(!lower.contains("referer:"));
    }
}

#[tokio::test]
async fn sixth_redirect_is_rejected_even_with_higher_option() {
    let six_hops = (1..=6)
        .map(|n| {
            format!("HTTP/1.1 302 Found\r\nLocation: /h{n}\r\nConnection: close\r\n\r\n")
                .into_bytes()
        })
        .collect();
    let (a2, _, s2) = spawn_http_sequence(six_hops).await;
    let mut over_opts = UrlFetchOptions::new(64);
    over_opts.max_redirects = 20;
    let err = fetch_url_bytes(
        &client_for(a2),
        &format!("http://fetch.example.test:{}/h0", a2.port()),
        over_opts,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(err, UrlFetchError::TooManyRedirects);
    s2.await.unwrap();
}

fn redir_resp(status: &str, location: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\nLocation: {location}\r\nConnection: close\r\n\r\n").into_bytes()
}

fn forbidden_redirect_cases(addr: SocketAddr) -> Vec<(Vec<u8>, UrlFetchError, &'static str)> {
    let p = addr.port();
    let abs = |code, tag| {
        (
            redir_resp(code, &format!("http://{addr}/{tag}")),
            UrlFetchError::Blocked(BLOCKED_REDIRECT_MSG),
            tag,
        )
    };
    let net = |code, tag| {
        (
            redir_resp(code, &format!("//127.0.0.1:{p}/{tag}")),
            UrlFetchError::InvalidRedirect("unsafe redirect authority"),
            tag,
        )
    };
    vec![
        abs("307 Temporary Redirect", "CANARY_307A"),
        net("307 Temporary Redirect", "CANARY_307N"),
        abs("308 Permanent Redirect", "CANARY_308A"),
        net("308 Permanent Redirect", "CANARY_308N"),
        (
            b"HTTP/1.1 300 Multiple Choices\r\nLocation: /CANARY_300\r\nContent-Length: 10\r\nConnection: close\r\n\r\nCANARY_300".to_vec(),
            UrlFetchError::HttpStatus(300),
            "CANARY_300",
        ),
    ]
}

#[tokio::test]
async fn redirect_307_308_and_non_2xx_never_hit_forbidden_target() {
    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cases = forbidden_redirect_cases(trap.local_addr().unwrap());
    let responses = cases.iter().map(|(raw, _, _)| raw.clone()).collect();
    let (a1, _, s1) = spawn_http_sequence(responses).await;
    let client = client_for(a1);
    let base = format!("http://fetch.example.test:{}", a1.port());
    let five = Duration::from_secs(5);
    for (idx, (_, expected, canary)) in cases.into_iter().enumerate() {
        let err = fetch_url_bytes(
            &client,
            &format!("{base}/{idx}"),
            UrlFetchOptions::new(64),
            five,
        )
        .await
        .unwrap_err();
        assert_eq!(err, expected);
        assert!(!err.to_string().contains(canary) && !format!("{err:?}").contains(canary));
    }
    s1.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), trap.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn byte_caps_and_content_encoding_are_enforced() {
    let opts = UrlFetchOptions::new(4);
    assert_eq!(opts, opts.clone());
    assert!(!format!("{opts:?}").is_empty());
    let responses = vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n1234".to_vec(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n12345".to_vec(),
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\n12345\r\n0\r\n\r\n".to_vec(),
        b"HTTP/1.1 200 OK\r\nContent-Encoding: identity\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
    ];
    let (addr, _, srv) = spawn_http_sequence(responses).await;
    let client = client_for(addr);
    let base = format!("http://fetch.example.test:{}", addr.port());
    let five = Duration::from_secs(5);
    let r1 = fetch_url_bytes(&client, &format!("{base}/exact"), opts.clone(), five).await;
    assert_eq!(r1.unwrap(), b"1234");
    let r2 = fetch_url_bytes(&client, &format!("{base}/cl"), opts.clone(), five).await;
    assert_eq!(
        r2,
        Err(UrlFetchError::ContentLengthExceeded {
            declared: 5,
            max_bytes: 4
        })
    );
    let r3 = fetch_url_bytes(&client, &format!("{base}/ch"), opts.clone(), five).await;
    assert_eq!(
        r3,
        Err(UrlFetchError::BodyLimitExceeded {
            received: 5,
            max_bytes: 4
        })
    );
    let r4 = fetch_url_bytes(&client, &format!("{base}/enc"), opts, five).await;
    assert_eq!(r4.unwrap(), b"ok");
    srv.await.unwrap();
}

#[tokio::test]
async fn invalid_chunked_body_returns_body_read_failed() {
    let (addr, _, srv) = spawn_http_sequence(vec![
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nZZZ\r\n"
            .to_vec(),
    ])
    .await;
    let err = fetch_url_bytes(
        &client_for(addr),
        &format!("http://fetch.example.test:{}/bad", addr.port()),
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(err, UrlFetchError::BodyReadFailed);
    srv.await.unwrap();
}

#[test]
fn overflow_truncation_and_client_build_errors_classify_cleanly() {
    assert_eq!(
        advance_body_len(u64::MAX, 1, 0),
        Err(UrlFetchError::BodySizeOverflow)
    );
    assert_eq!(
        verify_complete_body(Some(10), 4),
        Err(UrlFetchError::BodyReadFailed)
    );
    assert!(verify_complete_body(Some(4), 4).is_ok());

    let bad_builder = reqwest::Client::builder().user_agent("\r\ninvalid");
    assert_eq!(
        UrlFetchClient::from_test_builder(bad_builder, DEFAULT_CONNECT_TIMEOUT).unwrap_err(),
        UrlFetchError::ClientBuildFailed
    );
}

struct HostMapResolver(HashMap<String, SocketAddr>);

impl Resolve for HostMapResolver {
    fn resolve(&self, name: Name) -> Resolving {
        if let Some(addr) = self.0.get(name.as_str()).copied() {
            return Box::pin(async move { Ok(Box::new(std::iter::once(addr)) as Addrs) });
        }
        PublicOnlyDnsResolver::with_lookup(|_| async {
            Ok(vec![SocketAddr::from(([10, 0, 0, 1], 0))])
        })
        .resolve(name)
    }
}

#[tokio::test]
async fn blocked_dns_on_initial_and_redirect_hop_classifies_secret_free() {
    let blocked = PublicOnlyDnsResolver::with_lookup(|_| async {
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], 0))])
    });
    let blocked_client =
        UrlFetchClient::with_test_resolver(Arc::new(blocked), DEFAULT_CONNECT_TIMEOUT).unwrap();
    let err = fetch_url_bytes(
        &blocked_client,
        "http://blocked.example.test/CANARY_DNS",
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(err, UrlFetchError::Blocked(BLOCKED_URL_MSG));
    assert!(!err.to_string().contains("CANARY_DNS"));

    let (a1, _, s1) = spawn_http_sequence(vec![
        b"HTTP/1.1 302 Found\r\nLocation: http://badhop.example.test/CANARY_HOP\r\nConnection: close\r\n\r\n".to_vec(),
    ])
    .await;
    let mut map = HashMap::new();
    map.insert("start.example.test".to_string(), a1);
    let client =
        UrlFetchClient::with_test_resolver(Arc::new(HostMapResolver(map)), DEFAULT_CONNECT_TIMEOUT)
            .unwrap();
    let err2 = fetch_url_bytes(
        &client,
        &format!("http://start.example.test:{}/go", a1.port()),
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(err2, UrlFetchError::Blocked(BLOCKED_REDIRECT_MSG));
    assert!(!err2.to_string().contains("CANARY_HOP"));
    s1.await.unwrap();
}
