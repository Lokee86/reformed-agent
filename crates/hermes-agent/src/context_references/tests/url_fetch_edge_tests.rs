use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::context_references::tests::url_fetch_tests::{client_for, spawn_http_sequence};
use crate::context_references::url_fetch::{
    fetch_url_bytes, PublicOnlyDnsResolver, UrlFetchClient, UrlFetchOptions, CHUNK_RECEIVED_NOTIFY,
    DEFAULT_CONNECT_TIMEOUT,
};
use crate::context_references::url_policy::{UrlFetchError, BLOCKED_REDIRECT_MSG};
use crate::context_references::{
    fetch_url_for_budget, preprocess_with_url_budget, ContextReference, PreprocessTarget,
    UrlExpansionBudget, MAX_URL_REFS_PER_MESSAGE,
};

const PROXY_SUBPROCESS_ENV: &str = "HERMES_CONTEXT_URL_PROXY_TRAP_CHILD";
const PROXY_CHILD_DONE: &str = "HERMES_CONTEXT_URL_PROXY_CHILD_DONE";

async fn drain_http_headers(sock: &mut tokio::net::TcpStream) {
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
    let done = req.windows(4).any(|w| w == b"\r\n\r\n");
    assert!(done, "incomplete HTTP headers");
}

#[tokio::test]
async fn timeout_bounds_and_connect_error_are_secret_free() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let closed_client = client_for(SocketAddr::from(([127, 0, 0, 1], closed_port)));
    let url =
        format!("http://fetch.example.test:{closed_port}/blocked-dns-resolution?tok=CANARY_CONN");

    for timeout in [Duration::MAX, Duration::ZERO] {
        assert_eq!(
            fetch_url_bytes(&closed_client, &url, UrlFetchOptions::new(64), timeout)
                .await
                .unwrap_err(),
            UrlFetchError::Timeout
        );
    }
    let conn_err = fetch_url_bytes(
        &closed_client,
        &url,
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(conn_err, UrlFetchError::ConnectFailed);
    assert!(!conn_err.to_string().contains("CANARY_CONN"));
    assert!(!format!("{conn_err:?}").contains("CANARY_CONN"));
}

#[tokio::test]
async fn stalled_dns_enforces_connect_and_total_deadlines() {
    for (connect_to, total_to, outer) in [
        (
            DEFAULT_CONNECT_TIMEOUT,
            Duration::from_millis(100),
            Duration::from_secs(2),
        ),
        (
            Duration::from_millis(60),
            Duration::from_secs(5),
            Duration::from_secs(1),
        ),
    ] {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_r = Arc::clone(&hits);
        let stalled = PublicOnlyDnsResolver::with_lookup(move |_| {
            hits_r.fetch_add(1, Ordering::SeqCst);
            std::future::pending()
        });
        let client = UrlFetchClient::with_test_resolver(Arc::new(stalled), connect_to).unwrap();
        let err = tokio::time::timeout(
            outer,
            fetch_url_bytes(
                &client,
                "http://stalled.example.test/slow",
                UrlFetchOptions::new(64),
                total_to,
            ),
        )
        .await
        .expect("deadline must fire within outer bound")
        .unwrap_err();
        assert_eq!(err, UrlFetchError::Timeout);
        assert!(hits.load(Ordering::SeqCst) >= 1);
    }
}

async fn spawn_chunked_stall_server(
    release_eof: Arc<Notify>,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let slow_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_addr = slow_srv.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), slow_srv.accept())
            .await
            .unwrap()
            .unwrap();
        drain_http_headers(&mut sock).await;
        let head =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n1\r\na\r\n";
        sock.write_all(head).await.unwrap();
        sock.flush().await.unwrap();
        release_eof.notified().await;
        let _ = sock.write_all(b"0\r\n\r\n").await;
    });
    (slow_addr, task)
}

#[tokio::test(flavor = "current_thread")]
async fn slow_chunked_body_and_late_eof_time_out() {
    let got_chunk = Arc::new(Notify::new());
    let release_eof = Arc::new(Notify::new());
    let (slow_addr, srv_task) = spawn_chunked_stall_server(Arc::clone(&release_eof)).await;
    let client = client_for(slow_addr);
    let url = format!("http://fetch.example.test:{}/late-eof", slow_addr.port());
    let fetch_task = tokio::spawn(CHUNK_RECEIVED_NOTIFY.scope(
        Arc::clone(&got_chunk),
        async move {
            fetch_url_bytes(
                &client,
                &url,
                UrlFetchOptions::new(64),
                Duration::from_secs(10),
            )
            .await
        },
    ));
    tokio::time::timeout(Duration::from_secs(5), got_chunk.notified())
        .await
        .expect("client must receive chunk 1 before deadline advance");
    tokio::task::yield_now().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
    let err = tokio::time::timeout(Duration::from_secs(2), fetch_task)
        .await
        .expect("advanced deadline must fail fetch promptly")
        .unwrap()
        .unwrap_err();
    assert_eq!(err, UrlFetchError::Timeout);
    release_eof.notify_one();
    tokio::time::timeout(Duration::from_secs(5), srv_task)
        .await
        .unwrap()
        .unwrap();
}

fn is_peer_disconnect(res: io::Result<usize>) -> bool {
    res.map_or_else(
        |e| {
            matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            )
        },
        |n| n == 0,
    )
}

#[tokio::test]
async fn cancelled_fetch_aborts_cleanly() {
    let cancel_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cancel_addr = cancel_srv.local_addr().unwrap();
    let connected = Arc::new(Notify::new());
    let connected_srv = Arc::clone(&connected);
    let cancel_task = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), cancel_srv.accept())
            .await
            .unwrap()
            .unwrap();
        drain_http_headers(&mut sock).await;
        connected_srv.notify_one();
        let mut hold = [0u8; 8];
        let closed = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut hold))
            .await
            .expect("server did not observe prompt close");
        assert!(is_peer_disconnect(closed));
    });
    let client = client_for(cancel_addr);
    let fetch_task = tokio::spawn(async move {
        fetch_url_bytes(
            &client,
            &format!("http://fetch.example.test:{}/hang", cancel_addr.port()),
            UrlFetchOptions::new(64),
            Duration::from_secs(10),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), connected.notified())
        .await
        .unwrap();
    fetch_task.abort();
    assert!(fetch_task.await.unwrap_err().is_cancelled());
    assert!(is_peer_disconnect(Ok(0)));
    assert!(is_peer_disconnect(Err(io::Error::from(
        io::ErrorKind::ConnectionReset
    ))));
    assert!(!is_peer_disconnect(Err(io::Error::other("other"))));
    tokio::time::timeout(Duration::from_secs(2), cancel_task)
        .await
        .unwrap()
        .unwrap();
}

struct RebindResolver {
    calls: AtomicUsize,
    first: SocketAddr,
    rebound: SocketAddr,
}

impl Resolve for RebindResolver {
    fn resolve(&self, name: Name) -> Resolving {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let first = self.first;
            return Box::pin(async move { Ok(Box::new(std::iter::once(first)) as Addrs) });
        }
        let rebound = self.rebound;
        PublicOnlyDnsResolver::with_lookup(move |_| async move { Ok(vec![rebound]) }).resolve(name)
    }
}

#[tokio::test]
async fn forced_reconnect_dns_rebinding_makes_zero_hits_to_forbidden_target() {
    let (hop1_addr, _, hop1_srv) = spawn_http_sequence(vec![
        b"HTTP/1.1 302 Found\r\nLocation: /rebound\r\nConnection: close\r\n\r\n".to_vec(),
    ])
    .await;
    let evil = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let evil_addr = evil.local_addr().unwrap();

    let resolver = Arc::new(RebindResolver {
        calls: AtomicUsize::new(0),
        first: hop1_addr,
        rebound: evil_addr,
    });
    let client =
        UrlFetchClient::with_test_resolver(Arc::clone(&resolver), DEFAULT_CONNECT_TIMEOUT).unwrap();
    let err = fetch_url_bytes(
        &client,
        "http://rebind.example.test/start",
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(err, UrlFetchError::Blocked(BLOCKED_REDIRECT_MSG));
    assert!(resolver.calls.load(Ordering::SeqCst) >= 2);
    hop1_srv.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), evil.accept())
            .await
            .is_err()
    );
}

async fn run_proxy_trap_child() {
    let (ok_addr, _, ok_srv) = spawn_http_sequence(vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect".to_vec(),
    ])
    .await;
    let body = fetch_url_bytes(
        &client_for(ok_addr),
        &format!("http://fetch.example.test:{}/ok", ok_addr.port()),
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(body, b"direct");
    ok_srv.await.unwrap();

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let err = fetch_url_bytes(
        &client_for(closed_addr),
        &format!("https://fetch.example.test:{}/tls", closed_addr.port()),
        UrlFetchOptions::new(64),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(err, UrlFetchError::ConnectFailed);
    println!("{PROXY_CHILD_DONE}");
}

#[tokio::test]
async fn proxy_env_vars_are_ignored_in_isolated_subprocess() {
    if std::env::var_os(PROXY_SUBPROCESS_ENV).is_some() {
        run_proxy_trap_child().await;
        return;
    }

    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_addr = trap.local_addr().unwrap();
    let proxy = format!("http://{trap_addr}");
    // nosemgrep: rust.lang.security.current-exe.current-exe
    let exe = std::env::current_exe().unwrap();
    let mut cmd = tokio::process::Command::new(exe);
    cmd.kill_on_drop(true)
        .args([
            "--exact",
            "context_references::tests::url_fetch_edge_tests::proxy_env_vars_are_ignored_in_isolated_subprocess",
            "--nocapture",
        ])
        .env(PROXY_SUBPROCESS_ENV, "1")
        .env("NO_PROXY", "")
        .env("no_proxy", "");
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cmd.env(key, &proxy);
    }
    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && stdout.contains(PROXY_CHILD_DONE));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), trap.accept())
            .await
            .is_err()
    );
}

fn ok_html_response(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[tokio::test]
async fn aggregate_url_ref_cap_and_secret_canary_redaction() {
    let mut responses: Vec<Vec<u8>> = (0..(MAX_URL_REFS_PER_MESSAGE - 1))
        .map(|i| ok_html_response(&format!("<p>item-{i}</p>")))
        .collect();
    responses.push(
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 17\r\nConnection: close\r\n\r\nCANARY_404_SECRET"
            .to_vec(),
    );
    let (addr, seen, srv) = spawn_http_sequence(responses).await;
    let port = addr.port();
    let msg = (0..(MAX_URL_REFS_PER_MESSAGE + 2))
        .map(|i| format!("@url:http://fetch.example.test:{port}/CANARY_P{i}?key=CANARY_K{i}"))
        .collect::<Vec<_>>()
        .join(" ");

    let mut budget = UrlExpansionBudget::default_budget();
    budget.client = Some(client_for(addr));
    let target = PreprocessTarget {
        cwd: Path::new("."),
        context_length: 100_000,
        allowed_root: None,
    };
    let res = preprocess_with_url_budget(&msg, target, budget).await;
    srv.await.unwrap();
    assert_eq!(seen.lock().await.len(), MAX_URL_REFS_PER_MESSAGE);
    assert_eq!(res.warnings.len(), 2);
    assert!(res
        .warnings
        .iter()
        .any(|w| w == "@url: failed to fetch URL (HTTP 404)"));
    assert!(res
        .warnings
        .iter()
        .any(|w| w.contains("limit of 5 per message reached")));
    for canary in [
        "CANARY_P",
        "CANARY_K",
        "CANARY_404_SECRET",
        "fetch.example.test",
    ] {
        assert!(!res.message.contains(canary) && res.warnings.iter().all(|w| !w.contains(canary)));
    }
    assert!(res.message.contains("🌐 URL context (") && res.message.contains("item-0"));
}

#[tokio::test]
async fn aggregate_url_char_budget_and_timeout_budget_stop_further_fetches() {
    let responses = vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n1234567890".to_vec(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nABCDEFGHIJ".to_vec(),
    ];
    let (addr, seen, srv) = spawn_http_sequence(responses).await;
    let port = addr.port();
    let msg = format!(
        "@url:http://fetch.example.test:{port}/1 @url:http://fetch.example.test:{port}/2 \
         @url:http://fetch.example.test:{port}/3 @url:http://fetch.example.test:{port}/4"
    );
    let mut budget = UrlExpansionBudget::default_budget();
    budget.client = Some(client_for(addr));
    budget.remaining_chars = 15;
    let target = PreprocessTarget {
        cwd: Path::new("."),
        context_length: 100_000,
        allowed_root: None,
    };
    let res = preprocess_with_url_budget(&msg, target, budget).await;
    srv.await.unwrap();
    assert_eq!(seen.lock().await.len(), 2);
    assert!(res.message.contains("1234567890") && res.message.contains("ABCDE"));
    assert!(!res.message.contains("FGHIJ"));
    assert_eq!(res.warnings.len(), 1);
    assert!(res.warnings[0].contains("aggregate URL character budget reached"));

    let mut expired = UrlExpansionBudget::default_budget();
    expired.aggregate_timeout = Duration::ZERO;
    let target2 = PreprocessTarget {
        cwd: Path::new("."),
        context_length: 100_000,
        allowed_root: None,
    };
    let res2 = preprocess_with_url_budget(
        "@url:http://fetch.example.test/a @url:http://fetch.example.test/b",
        target2,
        expired,
    )
    .await;
    assert_eq!(res2.warnings.len(), 1);
    assert!(res2.warnings[0].contains("aggregate URL timeout reached"));
}

#[tokio::test]
async fn url_client_build_error_surfaces_secret_free_warning() {
    let mut bad_client = UrlExpansionBudget::default_budget();
    bad_client.client_builder = || Err(UrlFetchError::ClientBuildFailed);
    let target = PreprocessTarget {
        cwd: Path::new("."),
        context_length: 100_000,
        allowed_root: None,
    };
    let res = preprocess_with_url_budget(
        "@url:http://fetch.example.test/CANARY_BUILD_FAIL",
        target,
        bad_client,
    )
    .await;
    assert_eq!(res.warnings, vec!["@url: failed to build HTTP client"]);
    assert!(!res.message.contains("CANARY_BUILD_FAIL"));

    let mut expired_bad = UrlExpansionBudget::default_budget();
    expired_bad.client_builder = || Err(UrlFetchError::ClientBuildFailed);
    let reference = ContextReference {
        raw: "@url:http://fetch.example.test/expired".into(),
        kind: "url".into(),
        target: "http://fetch.example.test/expired".into(),
        start: 0,
        end: 0,
        line_start: None,
        line_end: None,
    };
    let err = fetch_url_for_budget(&reference, &mut expired_bad, tokio::time::Instant::now())
        .await
        .unwrap_err();
    assert_eq!(err, UrlFetchError::Timeout);
}
