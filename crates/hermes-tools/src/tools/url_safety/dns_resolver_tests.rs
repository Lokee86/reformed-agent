use super::*;
use crate::tools::url_safety::checked_fetch::{checked_get, checked_get_bytes, CheckedGetOptions};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const CHILD_MODE_ENV: &str = "HERMES_URL_SAFETY_DNS_TEST_CHILD";
const PROXY_ADDR_ENV: &str = "HERMES_URL_SAFETY_PROXY_ADDR";
const CHILD_DONE_MARKER: &str = "HERMES_URL_SAFETY_DNS_CHILD_DONE";

fn sock(ip: &str) -> SocketAddr {
    SocketAddr::new(IpAddr::from_str(ip).unwrap(), 0)
}

fn resolver_returning(policy: CheckedFetchPolicy, ips: Vec<SocketAddr>) -> SafePublicDnsResolver {
    SafePublicDnsResolver::with_lookup(policy, move |_host| {
        let ips = ips.clone();
        async move { Ok(ips) }
    })
}

async fn resolve_name(
    resolver: &SafePublicDnsResolver,
    host: &str,
) -> Result<Vec<SocketAddr>, String> {
    resolver.resolve_host(host).await.map_err(|e| e.to_string())
}

#[tokio::test]
async fn strict_resolver_blocks_localhost_metadata_and_dns_errors() {
    let strict = SafePublicDnsResolver::strict();
    for host in ["localhost", "127.0.0.1", "metadata.google.internal."] {
        assert!(resolve_name(&strict, host).await.is_err(), "{host}");
    }

    let lookup_hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&lookup_hits);
    let meta_resolver =
        SafePublicDnsResolver::with_lookup(CheckedFetchPolicy::StrictPublic, move |_| {
            hits_ref.fetch_add(1, Ordering::SeqCst);
            async { Ok(vec![sock("93.184.216.34")]) }
        });
    assert!(resolve_name(&meta_resolver, "METADATA.GOOGLE.INTERNAL.")
        .await
        .is_err());
    assert_eq!(lookup_hits.load(Ordering::SeqCst), 0);
    assert!(resolve_name(&meta_resolver, "public.example.test")
        .await
        .is_ok());
    assert_eq!(lookup_hits.load(Ordering::SeqCst), 1);

    let err_resolver =
        SafePublicDnsResolver::with_lookup(CheckedFetchPolicy::StrictPublic, |_| async {
            Err(io::Error::other("dns failure"))
        });
    assert!(resolve_name(&err_resolver, "example.test").await.is_err());
}

#[tokio::test]
async fn strict_resolver_blocks_empty_mixed_embedded_cloud_and_qq() {
    let bad_sets: &[(&str, &[&str])] = &[
        ("empty.test", &[]),
        ("mixed-v4.test", &["93.184.216.34", "127.0.0.1"]),
        (
            "mixed-v6.test",
            &["93.184.216.34", "::ffff:169.254.169.254"],
        ),
        ("azure-wireserver.test", &["93.184.216.34", "168.63.129.16"]),
        ("gcp-v6-meta.test", &["93.184.216.34", "fd20:ce::254"]),
        ("eks-pod-id.test", &["93.184.216.34", "fd00:ec2::23"]),
        ("nat64.test", &["64:ff9b::7f00:1"]),
        ("nat64-wire.test", &["64:ff9b::a83f:8110"]),
        ("nat64-doc.test", &["64:ff9b::c633:6401"]),
        ("nat64-local.test", &["64:ff9b:1::1"]),
        ("sixtofour.test", &["2002:c0a8:101::1"]),
        ("sixtofour-doc.test", &["2002:cb00:7101::1"]),
        ("siit-doc.test", &["::ffff:0:192.0.2.1"]),
        ("teredo.test", &["2001:0:4136:e378:8000:63bf:3fff:fdd2"]),
        ("multimedia.nt.qq.com.cn", &["198.18.0.23"]),
    ];
    for &(host, ips) in bad_sets {
        let res = resolver_returning(
            CheckedFetchPolicy::StrictPublic,
            ips.iter().map(|ip| sock(ip)).collect(),
        );
        assert!(resolve_name(&res, host).await.is_err(), "{host}");
    }
}

#[tokio::test]
async fn strict_resolver_blocks_non_public_iana_ranges_and_accepts_public() {
    let non_public = [
        "192.0.0.1",
        "192.0.2.1",
        "192.88.99.1",
        "198.51.100.1",
        "203.0.113.1",
        "240.0.0.1",
        "2002:c000:0001::1",
        "2002:a83f:8110::1",
        "::ffff:93.184.216.34",
        "64:ff9b::93.184.216.34",
        "2001:2::1",
        "2001:5::1",
        "2001:1ff::1",
        "2001:db8::1",
        "3fff::1",
        "5f00::1",
        "4000::1",
    ];
    for ip in non_public {
        let res = resolver_returning(
            CheckedFetchPolicy::StrictPublic,
            vec![sock("93.184.216.34"), sock(ip)],
        );
        assert!(resolve_name(&res, "nonpub.test").await.is_err(), "{ip}");
    }
    let good_ips = vec![
        sock("93.184.216.34"),
        sock("2606:4700:4700::1111"),
        sock("2002:5db8:d822::1"),
        sock("3fff:1000::1"),
    ];
    let good = resolver_returning(CheckedFetchPolicy::StrictPublic, good_ips.clone());
    assert_eq!(
        resolve_name(&good, "public.example.test").await.unwrap(),
        good_ips
    );
}

#[tokio::test]
async fn stateful_strict_resolver_blocks_second_rebound_lookup() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let resolver =
        SafePublicDnsResolver::with_lookup(CheckedFetchPolicy::StrictPublic, move |_| {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    Ok(vec![SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                        0,
                    )])
                } else {
                    Ok(vec![SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0)])
                }
            }
        });
    assert!(resolve_name(&resolver, "rebind.example.test").await.is_ok());
    assert!(resolve_name(&resolver, "rebind.example.test")
        .await
        .is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn safe_fetch_client_pool_limits_debug_and_build_error() {
    let strict_client = SafeFetchClient::strict(DEFAULT_CONNECT_TIMEOUT).unwrap();
    let strict_clone = strict_client.clone();
    assert_eq!(strict_clone.policy(), CheckedFetchPolicy::StrictPublic);
    assert!(format!("{strict_client:?}").contains("StrictPublic"));

    let pool = SafeFetchPoolLimits {
        pool_idle_timeout: Duration::from_secs(2),
        pool_max_idle_per_host: 4,
    };
    let pool_copy = pool;
    assert_eq!(pool_copy, pool);
    assert!(format!("{pool:?}").contains("pool_max_idle_per_host"));
    let pooled = SafeFetchClient::with_pool_limits(
        CheckedFetchPolicy::StrictPublic,
        DEFAULT_CONNECT_TIMEOUT,
        pool,
    )
    .unwrap();
    assert_eq!(pooled.policy(), CheckedFetchPolicy::StrictPublic);

    let err = SafeFetchClient::from_test_builder(
        Client::builder().user_agent("\r\n"),
        CheckedFetchPolicy::StrictPublic,
        DEFAULT_CONNECT_TIMEOUT,
    )
    .unwrap_err();
    assert_eq!(err, CheckedFetchError::ClientBuildFailed);
    assert_eq!(err.to_string(), "Failed to build HTTP client");
    assert_eq!(format!("{BlockedDnsError:?}"), "BlockedDnsError");
}

async fn check_child_policy_modes() {
    assert!(resolve_name(&SafePublicDnsResolver::strict(), "127.0.0.1")
        .await
        .is_err());
    let gw_allow = resolver_returning(
        CheckedFetchPolicy::HonorPrivateUrlsConfig,
        vec![sock("127.0.0.1")],
    );
    assert!(resolve_name(&gw_allow, "local.test").await.is_ok());
    for blocked in [
        "169.254.169.254",
        "168.63.129.16",
        "fd20:ce::254",
        "fd00:ec2::23",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b:1::1",
        "2001:0::1",
    ] {
        let gw = resolver_returning(
            CheckedFetchPolicy::HonorPrivateUrlsConfig,
            vec![sock("93.184.216.34"), sock(blocked)],
        );
        assert!(resolve_name(&gw, "meta.test").await.is_err(), "{blocked}");
    }
}

async fn check_child_proxy_bypass() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let origin_task = tokio::spawn(async move {
        let (mut s, _) = origin.accept().await.unwrap();
        let mut buf = [0u8; 512];
        let _ = s.read(&mut buf).await;
        let _ = s
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await;
    });
    let client = SafeFetchClient::new(
        CheckedFetchPolicy::HonorPrivateUrlsConfig,
        DEFAULT_CONNECT_TIMEOUT,
    )
    .unwrap();
    let opts = CheckedGetOptions::new(Duration::from_secs(5), 64);
    let (body, _) = checked_get_bytes(&client, &format!("http://{origin_addr}/ok"), opts)
        .await
        .unwrap();
    assert_eq!(body, b"ok");
    origin_task.await.unwrap();

    // Positive control: a default reqwest client MUST route through HTTP_PROXY.
    let mut probe = reqwest::Url::parse("https://proxy-probe.example.test/control").unwrap();
    probe.set_scheme("http").unwrap();
    let proxied = reqwest::Client::builder()
        .build()
        .unwrap()
        .get(probe)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(proxied.as_ref(), b"proxied");
}

async fn check_child_forced_reconnect_rebinding() {
    let rebind_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rebind_addr = rebind_srv.local_addr().unwrap();
    let srv_task = tokio::spawn(async move {
        let (mut s, _) = rebind_srv.accept().await.unwrap();
        let mut buf = [0u8; 512];
        let _ = s.read(&mut buf).await;
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://rebind.test:{}/hop2\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            rebind_addr.port()
        );
        let _ = s.write_all(resp.as_bytes()).await;
    });
    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&lookup_calls);
    let resolver =
        SafePublicDnsResolver::with_lookup(CheckedFetchPolicy::HonorPrivateUrlsConfig, move |_| {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            async move {
                let ip = if n == 0 {
                    "127.0.0.1"
                } else {
                    "169.254.169.254"
                };
                Ok(vec![sock(ip)])
            }
        });
    let client = SafeFetchClient::with_test_resolver(
        CheckedFetchPolicy::HonorPrivateUrlsConfig,
        Arc::new(resolver),
        DEFAULT_CONNECT_TIMEOUT,
    )
    .unwrap();
    let opts = CheckedGetOptions::new(Duration::from_secs(5), 64);
    let url = format!("http://rebind.test:{}/hop1", rebind_addr.port());
    let err = tokio::time::timeout(Duration::from_secs(3), checked_get(&client, &url, opts))
        .await
        .expect("blocked before connecting to IMDS")
        .err()
        .expect("rebound second hop must be blocked");
    assert!(matches!(err, CheckedFetchError::Blocked(msg) if msg.contains("redirect target")));
    assert_eq!(lookup_calls.load(Ordering::SeqCst), 2);
    srv_task.await.unwrap();
}

async fn run_proxy_control_trap(trap: TcpListener) -> String {
    let (mut sock, _) = tokio::time::timeout(Duration::from_secs(10), trap.accept())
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
    let _ = sock
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nproxied")
        .await;
    let _ = sock.shutdown().await;
    let extra = tokio::time::timeout(Duration::from_millis(50), trap.accept()).await;
    assert!(extra.is_err());
    String::from_utf8_lossy(&req).into_owned()
}

#[tokio::test]
async fn proxy_trap_and_forced_reconnect_rebinding_subprocess() {
    if std::env::var_os(CHILD_MODE_ENV).is_some() {
        check_child_policy_modes().await;
        check_child_forced_reconnect_rebinding().await;
        check_child_proxy_bypass().await;
        println!("{CHILD_DONE_MARKER}");
        return;
    }
    let empty_home = tempfile::tempdir().unwrap();
    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_addr = trap.local_addr().unwrap();
    let trap_task = tokio::spawn(run_proxy_control_trap(trap));
    let proxy_url = format!("http://{trap_addr}");
    // nosemgrep: rust.lang.security.current-exe.current-exe
    let exe = std::env::current_exe().expect("test binary path");
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("--exact")
        .arg("tools::url_safety::dns_resolver::tests::proxy_trap_and_forced_reconnect_rebinding_subprocess")
        .arg("--nocapture")
        .env_remove("REQUEST_METHOD")
        .env(CHILD_MODE_ENV, "1")
        .env(PROXY_ADDR_ENV, &proxy_url)
        .env("HERMES_HOME", empty_home.path())
        .env("HTTP_PROXY", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("all_proxy", &proxy_url)
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .env("HERMES_ALLOW_PRIVATE_URLS", "true")
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .expect("subprocess timed out")
        .expect("spawn subprocess");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && stdout.contains(CHILD_DONE_MARKER));
    let seen = tokio::time::timeout(Duration::from_secs(5), trap_task)
        .await
        .unwrap()
        .unwrap();
    assert!(seen.starts_with("GET ") && seen.contains("proxy-probe.example.test/control "));
}
